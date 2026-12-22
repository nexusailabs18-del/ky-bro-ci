//! W424A test/benchmark support: a `DomWrapperBridge` over a real
//! `dom::Document` arena.
//!
//! This file is included by `tests/w424a_dom_wrapper.rs` and
//! `examples/w424a_wrapper_bench.rs` via `#[path]`; it is not part of the
//! `jsrt` library (the library has no `dom` dependency — the seam stays
//! engine- and DOM-agnostic). cdp's production adapter has the same shape
//! but owns whatever interior mutability its document storage uses; here a
//! `Mutex<Document>` is enough.
#![allow(dead_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use dom::node::NodeId;
use dom::{Document, NodeType};

use jsrt::dom_wrapper::{
    DomWrapperBridge, DomWrapperInstall, BULK_ATTRS, BULK_LINKS, BULK_TEXT, BULK_VISIBLE_ONLY,
    NODE_TYPE_COMMENT, NODE_TYPE_DOCUMENT_FRAGMENT, NODE_TYPE_DOCUMENT_TYPE, NODE_TYPE_ELEMENT,
    NODE_TYPE_PROCESSING_INSTRUCTION, NODE_TYPE_TEXT,
};

pub struct DomArenaBridge {
    doc: Mutex<Document>,
    /// Number of `ensure_handle` calls that actually minted a handle; lets a
    /// benchmark/test prove lazy creation (0 until first `wrap`).
    pub handles_minted: AtomicU64,
}

impl DomArenaBridge {
    pub fn new(doc: Document) -> Arc<Self> {
        Arc::new(Self {
            doc: Mutex::new(doc),
            handles_minted: AtomicU64::new(0),
        })
    }

    pub fn from_html(html: &str) -> Arc<Self> {
        Self::new(dom::parse_html(html))
    }

    /// Mutate the document between JS evaluations (tests / benchmarks).
    pub fn mutate<R>(&self, f: impl FnOnce(&mut Document) -> R) -> R {
        let mut doc = self.doc.lock().unwrap();
        f(&mut doc)
    }

    /// Read the document (e.g. to compare bridge answers with direct DOM).
    pub fn read<R>(&self, f: impl FnOnce(&Document) -> R) -> R {
        let doc = self.doc.lock().unwrap();
        f(&doc)
    }

    pub fn live_handle_count(&self) -> usize {
        self.doc.lock().unwrap().wrapper_live_count()
    }

    fn id(node: u64) -> NodeId {
        NodeId(node as u32)
    }
}

fn dom_node_type(t: Option<NodeType>) -> Option<u8> {
    match t? {
        NodeType::Vacant => None,
        NodeType::Element => Some(NODE_TYPE_ELEMENT),
        NodeType::Text => Some(NODE_TYPE_TEXT),
        NodeType::Comment => Some(NODE_TYPE_COMMENT),
        NodeType::Doctype => Some(NODE_TYPE_DOCUMENT_TYPE),
        NodeType::DocumentFragment => Some(NODE_TYPE_DOCUMENT_FRAGMENT),
        NodeType::ProcessingInstruction => Some(NODE_TYPE_PROCESSING_INSTRUCTION),
    }
}

impl DomWrapperBridge for DomArenaBridge {
    fn ensure_handle(&self, node: u64) -> Option<(u32, u32)> {
        let mut doc = self.doc.lock().unwrap();
        let before = doc.wrapper_live_count();
        let h = doc.ensure_wrapper_handle(Self::id(node))?;
        if doc.wrapper_live_count() > before {
            self.handles_minted.fetch_add(1, Ordering::Relaxed);
        }
        Some((h.slot(), h.generation()))
    }

    fn resolve_handle(&self, slot: u32, generation: u32) -> Option<u64> {
        let doc = self.doc.lock().unwrap();
        doc.resolve_wrapper_handle(dom::WrapperHandle::new(slot, generation))
            .map(|n| n.as_u32() as u64)
    }

    fn release_handle(&self, slot: u32, generation: u32) -> bool {
        let mut doc = self.doc.lock().unwrap();
        doc.release_wrapper_handle(dom::WrapperHandle::new(slot, generation))
    }

    fn prune_handles(&self) -> usize {
        self.doc.lock().unwrap().prune_wrapper_handles()
    }

    fn live_handles(&self) -> usize {
        self.doc.lock().unwrap().wrapper_live_count()
    }

    fn wrapper_version(&self, node: u64) -> Option<u32> {
        let doc = self.doc.lock().unwrap();
        doc.arena
            .is_live(Self::id(node))
            .then(|| doc.wrapper_version(Self::id(node)))
    }

    fn node_type(&self, node: u64) -> Option<u8> {
        let doc = self.doc.lock().unwrap();
        dom_node_type(doc.arena.node_type(Self::id(node)))
    }

    fn node_tag(&self, node: u64) -> Option<String> {
        let doc = self.doc.lock().unwrap();
        doc.node(Self::id(node))
            .and_then(|n| n.tag_name())
            .map(|s| s.to_string())
    }

    fn node_attr(&self, node: u64, name: &str) -> Option<String> {
        let doc = self.doc.lock().unwrap();
        let mut out = String::new();
        doc.get_attr_into(Self::id(node), name, &mut out)
            .then_some(out)
    }

    fn node_attrs(&self, node: u64) -> Vec<(String, String)> {
        let doc = self.doc.lock().unwrap();
        doc.node(Self::id(node))
            .and_then(|n| n.data.as_element())
            .map(|e| {
                e.attrs
                    .iter()
                    .map(|a| (a.name.clone(), a.value.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn node_text(&self, node: u64, visible_only: bool) -> Option<String> {
        let doc = self.doc.lock().unwrap();
        let id = Self::id(node);
        let data = doc.node(id)?;
        let mut out = String::new();
        match &data.data {
            dom::NodeData::Text(s) | dom::NodeData::Comment(s) => out.push_str(s),
            dom::NodeData::ProcessingInstruction { data, .. } => out.push_str(data),
            dom::NodeData::Doctype { name, .. } => out.push_str(name),
            dom::NodeData::DocumentFragment => {
                if visible_only {
                    doc.collect_text_into(id, &mut out);
                } else {
                    doc.text_content_into(id, &mut out);
                }
            }
            dom::NodeData::Element(_) => {
                if visible_only {
                    doc.collect_text_into(id, &mut out);
                } else {
                    doc.text_content_into(id, &mut out);
                }
            }
        }
        Some(out)
    }

    fn node_parent(&self, node: u64) -> Option<u64> {
        let doc = self.doc.lock().unwrap();
        doc.parent(Self::id(node)).map(|n| n.as_u32() as u64)
    }

    fn node_first_child(&self, node: u64) -> Option<u64> {
        let doc = self.doc.lock().unwrap();
        doc.first_child(Self::id(node)).map(|n| n.as_u32() as u64)
    }

    fn node_last_child(&self, node: u64) -> Option<u64> {
        let doc = self.doc.lock().unwrap();
        doc.last_child(Self::id(node)).map(|n| n.as_u32() as u64)
    }

    fn node_next_sibling(&self, node: u64) -> Option<u64> {
        let doc = self.doc.lock().unwrap();
        doc.next_sibling(Self::id(node)).map(|n| n.as_u32() as u64)
    }

    fn node_prev_sibling(&self, node: u64) -> Option<u64> {
        let doc = self.doc.lock().unwrap();
        doc.prev_sibling(Self::id(node)).map(|n| n.as_u32() as u64)
    }

    fn node_children(&self, node: u64) -> Vec<u64> {
        let doc = self.doc.lock().unwrap();
        doc.children(Self::id(node))
            .map(|c| c.iter().map(|n| n.as_u32() as u64).collect())
            .unwrap_or_default()
    }

    fn document_root(&self) -> Option<u64> {
        let doc = self.doc.lock().unwrap();
        doc.document_element().map(|n| n.as_u32() as u64)
    }

    fn select_all(&self, root: u64, selector: &str, exclude_root: bool) -> Result<Vec<u64>, String> {
        let doc = self.doc.lock().unwrap();
        let id = Self::id(root);
        let mut out = Vec::new();
        let res = if exclude_root {
            doc.select_descendants_with(id, selector, |n| out.push(n.as_u32() as u64))
        } else {
            doc.select_all_with_root(id, selector, |n| out.push(n.as_u32() as u64))
        };
        res.map_err(|e| e.to_string())?;
        Ok(out)
    }

    fn bulk_read(&self, root: u64, flags: u32) -> Result<serde_json::Value, String> {
        let doc = self.doc.lock().unwrap();
        let opts = dom::ExtractionOptions {
            include_text: flags & BULK_TEXT != 0,
            include_attrs: flags & BULK_ATTRS != 0,
            include_links: flags & BULK_LINKS != 0,
            only_visible: flags & BULK_VISIBLE_ONLY != 0,
        };
        let snap = doc.extraction_snapshot_with(Self::id(root), &opts);
        Ok(serde_json::json!({
            "ok": true,
            "root": snap.root.as_u32(),
            "text": snap.text,
            "attrs": snap.attrs.iter().map(|a| serde_json::json!({
                "node": a.node.as_u32(), "tag": a.tag, "name": a.name, "value": a.value
            })).collect::<Vec<_>>(),
            "links": snap.links.iter().map(|l| serde_json::json!({
                "node": l.node.as_u32(), "href": l.href, "resolved": l.resolved, "text": l.text
            })).collect::<Vec<_>>(),
            "elements_visited": snap.elements_visited,
            "text_nodes": snap.text_nodes,
            "hidden_nodes_skipped": snap.hidden_nodes_skipped,
        }))
    }
}

/// Install the bridge on a context and return both handles (test helper).
pub fn install(
    ctx: &mut dyn jsrt::engine::JsContextHandle,
    bridge: Arc<DomArenaBridge>,
) -> Result<DomWrapperInstall, String> {
    jsrt::dom_wrapper::install_dom_wrapper_bridge(ctx, bridge)
}