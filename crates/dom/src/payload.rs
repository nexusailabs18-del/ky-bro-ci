//! KYVELIX-W430A — compact arena→JS-wrapper-bridge payloads.
//!
//! The W424A `jsrt::dom_wrapper` bridge returns JSON strings per host call;
//! W386A measured ~3 µs JSON-per-call host tax and ~12 µs/op DOM bridge cost
//! (W424A: 4–35 µs/host-op, bulk_read serde_json→JS conversion 2–4× snapshot
//! time). This module gives cdp/wiring a compact binary reply format built
//! directly from the Rust arena into a **caller-provided `Vec<u8>`** that is
//! cleared and reused across replies (warm encodes do zero allocations).
//!
//! ## Wire format (all little-endian; `uvarint` = unsigned LEB128)
//!
//! Every reply is a frame:
//!
//! ```text
//! [0x4B 'K', 0x50 'P']  magic
//! u8 version             (= PAYLOAD_VERSION, 1)
//! u8 kind                (= PayloadKind)
//! uvarint mutation_epoch (Document::mutation_epoch at reply time)
//! <body depending on kind>
//! ```
//!
//! A **handle** (`WrapperHandle`, W421A) is encoded as `uvarint(slot+1)` then
//! `uvarint(generation)`; `slot+1 == 0` (a single zero byte) means "no
//! handle". Handles are pure integers — no JS reference ever lives in Rust.
//! Generation validation stays in `Document::resolve_wrapper_handle`.
//!
//! A **node record** body (kind `Node` = one record; kind `NodeBatch` =
//! `u32le count` then `count` records in pre-order):
//!
//! ```text
//! u8 field_flags       bitmask RECORD_* controlling the optional fields
//! u8 node_type         DOM numbering (1 element, 3 text, 7 PI, 8 comment,
//!                      10 doctype, 11 fragment)
//! u8 node_flags        NodeFlags bits (CONNECTED/SHADOW_HOST/…/EDITABLE)
//! u8 vis_flags         bit0 visible, bit1 display_none, bit2 visibility_hidden
//!                      (W410A own inline flags), bit3 effective inline-hidden
//!                      subtree (matches is_inline_hidden_subtree)
//! uvarint wrapper_version  per-node mutation version (cache invalidation)
//! handle self
//! [str tag]            if RECORD_TAG    (element tag / PI target)
//! [str own_text]       if RECORD_TEXT   (text/comment/PI data/doctype name)
//! [uvarint n, n× (str name, str value)] if RECORD_ATTRS
//! [handle parent]      if RECORD_PARENT (hole = no parent)
//! [handle prev]        if RECORD_PREV_SIBLING
//! [handle next]        if RECORD_NEXT_SIBLING
//! [uvarint n, n× handle] if RECORD_CHILDREN
//! ```
//!
//! `str` = `uvarint byte_len` followed by UTF-8 bytes. Optional fields are
//! always written in the fixed order above, so a decoder reads the presence
//! bits and then consumes fields in order.
//!
//! Reply bodies:
//!
//! | kind | body |
//! |---|---|
//! | `Node` | one node record |
//! | `NodeBatch` | `u32le count` + `count` node records (pre-order) |
//! | `Attr` | `u8 present`, `str value` (empty when absent) |
//! | `MutationAck` | `u8 ok`, `uvarint node wrapper_version` (header epoch updated) |
//! | `Handle` | `u8 present` + handle when present |
//! | `HandleList` | `u32le count` + `count` handles |
//! | `Text` | `u8 visible_only`, `u32le byte_len` + UTF-8 text |
//! | `Extraction` | `u32le root`, `u32le elements_visited`, `u32le text_nodes`, `u32le hidden_skipped`, `u32le fact_count`, facts (see below), `str text` |
//!
//! Extraction facts are written in document order: `u8 kind` (0 = attr,
//! 1 = link). Attr: `uvarint node`, `str tag`, `str name`, `str value`.
//! Link: `uvarint node`, `str href`, `u8 has_resolved` (+ `str resolved`),
//! `str text`. Decoding partitions facts into attrs/links (order preserved
//! per kind), yielding an exact `ExtractionSnapshot` match.
//!
//! ## cdp wiring map (W424A host fn → dom builder)
//!
//! | host fn (`__kyvelix_dom_*`) | dom builder |
//! |---|---|
//! | `ensure` | `payload_ensure_handle` (or `payload_wrap_metadata`) |
//! | `resolve` | `Document::resolve_wrapper_handle` / `payload_ensure_handle` |
//! | `release` | `Document::release_wrapper_handle` |
//! | `prune` | `Document::prune_wrapper_handles` |
//! | `live` | `Document::wrapper_live_count` |
//! | `version` | `payload_node_record(node, 0, out)` (record carries wrapper_version) |
//! | `type` | `payload_node_record(node, 0, out)` |
//! | `tag` | `payload_node_record(node, RECORD_TAG, out)` |
//! | `attr` | `payload_get_attr` |
//! | `attrs` | `payload_node_record(node, RECORD_ATTRS, out)` |
//! | `text` | `payload_text_content` |
//! | `parent` | `payload_parent` |
//! | `first_child` | `payload_first_child` |
//! | `last_child` | `payload_last_child` |
//! | `next_sibling` | `payload_next_sibling` |
//! | `prev_sibling` | `payload_prev_sibling` |
//! | `children` | `payload_children` |
//! | `select` | `payload_query_selector_all` (`exclude_root=true` for Element) |
//! | `bulk` | `payload_extraction` (flags → `ExtractionOptions`) |
//! | `root` | `payload_ensure_handle(document_element)` |
//! | (new, mutation mirror) | `payload_set_attr` / `payload_remove_attr` |
//! | (new, subtree/batch) | `payload_wrap_metadata`, `payload_subtree` |
//!
//! Handle-taking host fns (`attr`, `text`, `children`, …) take
//! `(slot, generation)`; cdp resolves the handle to a `NodeId` first
//! (`resolve_wrapper_handle`), then calls the matching builder with that
//! `NodeId`.
//!
//! KYVELIX-W443A: every handle-minting builder (and every read-only builder)
//! now takes `&self` — the per-document `WrapperTable` lives behind
//! `Mutex<WrapperTable>`, so builders work directly on `Arc<Document>` /
//! `&Document`. Existing `&mut Document` call sites keep compiling unchanged
//! (a `&mut` reborrows as `&`), so no separate delegate is required. Only
//! true arena mutators (`payload_set_attr`, `payload_remove_attr`) still take
//! `&mut self`.

use crate::arena::NodeData;
use crate::document::SelectorError;
use crate::extract::{ExtractSink, ExtractionOptions};
use crate::node::NodeId;
use crate::soa::NodeType;
use crate::wrapper::WrapperHandle;
use crate::Document;
use smallvec::SmallVec;

/// Frame magic (`"KP"` = Kyvelix Payload).
pub const PAYLOAD_MAGIC: [u8; 2] = *b"KP";
pub const PAYLOAD_VERSION: u8 = 1;

/// Reply frame kinds.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadKind {
    /// One node record.
    Node = 1,
    /// `u32le count` + count node records in pre-order.
    NodeBatch = 2,
    /// Attribute lookup: present byte + string.
    Attr = 3,
    /// Mutation acknowledgement: ok byte + node wrapper_version.
    MutationAck = 4,
    /// Single handle (present byte + handle).
    Handle = 5,
    /// `u32le count` + handles.
    HandleList = 6,
    /// Text content: visible_only byte + u32le len + UTF-8.
    Text = 7,
    /// Extraction snapshot.
    Extraction = 8,
    /// Boolean reply: `u8` (0/1).
    Bool = 9,
    /// Unsigned integer reply: `uvarint`.
    Number = 10,
    /// Optional string reply: `u8 present`, `str value`.
    String = 11,
    /// Generic status reply: `u8 ok`, `uvarint detail` (op-specific).
    Status = 12,
    /// Optional raw node id reply: `u8 present`, `uvarint node`.
    NodeId = 13,
}

/// Node-record optional field flags (byte 0 of every record).
pub const RECORD_TAG: u8 = 1 << 0;
pub const RECORD_TEXT: u8 = 1 << 1;
pub const RECORD_ATTRS: u8 = 1 << 2;
pub const RECORD_PARENT: u8 = 1 << 3;
pub const RECORD_PREV_SIBLING: u8 = 1 << 4;
pub const RECORD_NEXT_SIBLING: u8 = 1 << 5;
pub const RECORD_CHILDREN: u8 = 1 << 6;
/// All optional node-record fields (wrap metadata).
pub const RECORD_ALL: u8 =
    RECORD_TAG | RECORD_TEXT | RECORD_ATTRS | RECORD_PARENT | RECORD_PREV_SIBLING
        | RECORD_NEXT_SIBLING | RECORD_CHILDREN;

/// Visibility bits in a record's `vis_flags` byte.
pub const VIS_VISIBLE: u8 = 1 << 0;
pub const VIS_DISPLAY_NONE: u8 = 1 << 1;
pub const VIS_VISIBILITY_HIDDEN: u8 = 1 << 2;
pub const VIS_EFFECTIVE_HIDDEN: u8 = 1 << 3;

// ---------------------------------------------------------------------------
// Encoding primitives (pub(crate) so extract.rs / tests can share them)
// ---------------------------------------------------------------------------

#[inline]
pub(crate) fn put_uvarint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
pub(crate) fn put_u32_le(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn patch_u32_le(out: &mut [u8], pos: usize, v: u32) {
    out[pos..pos + 4].copy_from_slice(&v.to_le_bytes());
}

#[inline]
pub(crate) fn put_str(out: &mut Vec<u8>, s: &str) {
    put_uvarint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

#[inline]
pub(crate) fn put_handle(out: &mut Vec<u8>, h: Option<WrapperHandle>) {
    match h {
        Some(h) if h.is_valid() => {
            put_uvarint(out, h.slot() as u64 + 1);
            put_uvarint(out, h.generation() as u64);
        }
        _ => out.push(0),
    }
}

#[inline]
pub(crate) fn begin_frame(out: &mut Vec<u8>, kind: PayloadKind, epoch: u32) {
    out.clear();
    out.reserve(32);
    out.extend_from_slice(&PAYLOAD_MAGIC);
    out.push(PAYLOAD_VERSION);
    out.push(kind as u8);
    put_uvarint(out, epoch as u64);
}

#[inline]
fn dom_node_type(nt: NodeType) -> u8 {
    match nt {
        NodeType::Element => 1,
        NodeType::Text => 3,
        NodeType::ProcessingInstruction => 7,
        NodeType::Comment => 8,
        NodeType::Doctype => 10,
        NodeType::DocumentFragment => 11,
        NodeType::Vacant => 0,
    }
}

#[inline]
fn vis_byte(own_flags: u8, eff_hidden: bool) -> u8 {
    (own_flags & 0x07) | if eff_hidden { VIS_EFFECTIVE_HIDDEN } else { 0 }
}

#[inline]
fn node_tag<'a>(doc: &'a Document, id: NodeId) -> &'a str {
    match doc.node(id).map(|n| &n.data) {
        Some(NodeData::Element(e)) => e.tag_name.as_str(),
        Some(NodeData::ProcessingInstruction { target, .. }) => target.as_str(),
        _ => "",
    }
}

#[inline]
fn node_own_text<'a>(doc: &'a Document, id: NodeId) -> &'a str {
    match doc.node(id).map(|n| &n.data) {
        Some(NodeData::Text(s)) | Some(NodeData::Comment(s)) => s.as_str(),
        Some(NodeData::ProcessingInstruction { data, .. }) => data.as_str(),
        Some(NodeData::Doctype { name, .. }) => name.as_str(),
        _ => "",
    }
}

fn compute_vis_single(doc: &Document, id: NodeId) -> u8 {
    let (anc_dn, anc_vh) = doc.arena.ancestor_inline_state(id);
    let own = doc.arena.inline_visibility_flags(id);
    let (own_dn, own_vis) = doc.arena.inline_visibility_own_state(id);
    let eff_vh = own_vis.unwrap_or(anc_vh);
    let eff_hidden = anc_dn || own_dn || eff_vh;
    vis_byte(own, eff_hidden)
}

impl Document {
    /// Write one node-record body (no frame header) into `out`.
    /// `vis` is precomputed by the caller (single or DFS-propagated).
    fn write_record_body(
        &self,
        id: NodeId,
        opts: u8,
        vis: u8,
        out: &mut Vec<u8>,
    ) -> bool {
        let Some(nt) = self.arena.node_type(id) else {
            return false;
        };
        let node_flags = self.arena.flags(id).bits() as u8;
        let version = self.arena.wrapper_version(id);
        let Some(handle) = self.ensure_wrapper_handle(id) else {
            return false;
        };
        out.push(opts);
        out.push(dom_node_type(nt));
        out.push(node_flags);
        out.push(vis);
        put_uvarint(out, version as u64);
        put_handle(out, Some(handle));
        if opts & RECORD_TAG != 0 {
            put_str(out, node_tag(self, id));
        }
        if opts & RECORD_TEXT != 0 {
            put_str(out, node_own_text(self, id));
        }
        if opts & RECORD_ATTRS != 0 {
            let Some(node) = self.node(id) else {
                return false;
            };
            match node.data.as_element() {
                Some(elem) => {
                    put_uvarint(out, elem.attrs.len() as u64);
                    for attr in elem.attrs.iter() {
                        put_str(out, &attr.name);
                        put_str(out, &attr.value);
                    }
                }
                None => put_uvarint(out, 0),
            }
        }
        if opts & RECORD_PARENT != 0 {
            let p = self.parent(id);
            let h = p.and_then(|n| self.ensure_wrapper_handle(n));
            put_handle(out, h);
        }
        if opts & RECORD_PREV_SIBLING != 0 {
            let s = self.prev_sibling(id);
            let h = s.and_then(|n| self.ensure_wrapper_handle(n));
            put_handle(out, h);
        }
        if opts & RECORD_NEXT_SIBLING != 0 {
            let s = self.next_sibling(id);
            let h = s.and_then(|n| self.ensure_wrapper_handle(n));
            put_handle(out, h);
        }
        if opts & RECORD_CHILDREN != 0 {
            let count = self.arena.child_count(id).unwrap_or(0);
            put_uvarint(out, count as u64);
            let mut cur = self.first_child(id);
            while let Some(child) = cur {
                let h = self.ensure_wrapper_handle(child);
                put_handle(out, h);
                cur = self.next_sibling(child);
            }
        }
        true
    }

    pub(crate) fn write_handle_frame(&self, h: Option<WrapperHandle>, out: &mut Vec<u8>) {
        begin_frame(out, PayloadKind::Handle, self.mutation_epoch);
        match h {
            Some(h) if h.is_valid() => {
                out.push(1);
                put_handle(out, Some(h));
            }
            _ => out.push(0),
        }
    }

    /// **wrap(node) metadata** — full node record (`RECORD_ALL`): type, tag,
    /// own text, attrs, wrapper version/epoch, self + parent/sibling/children
    /// handles, visibility flags. Returns `false` (buffer cleared) when the
    /// node is not live. Mints the node's handle idempotently (no JS ref).
    pub fn payload_wrap_metadata(&self, node: NodeId, out: &mut Vec<u8>) -> bool {
        self.payload_node_record(node, RECORD_ALL, out)
    }

    /// Single node record with selectable optional fields (`RECORD_*`).
    /// Buffer is cleared and reused. Returns `false` (cleared) for dead nodes.
    pub fn payload_node_record(
        &self,
        node: NodeId,
        opts: u8,
        out: &mut Vec<u8>,
    ) -> bool {
        if !self.arena.is_live(node) {
            out.clear();
            return false;
        }
        begin_frame(out, PayloadKind::Node, self.mutation_epoch);
        let vis = compute_vis_single(self, node);
        self.write_record_body(node, opts, vis, out)
    }

    /// **subtree snapshot** — `NodeBatch` frame with one record per node in
    /// pre-order (including `root`). Visibility propagation is O(1)/node with
    /// a depth-only inline stack (no width-sized stack, no intermediate Vec).
    /// Returns the number of records written (0 for dead root, frame still
    /// well-formed with count 0).
    pub fn payload_subtree(&self, root: NodeId, opts: u8, out: &mut Vec<u8>) -> usize {
        begin_frame(out, PayloadKind::NodeBatch, self.mutation_epoch);
        let count_pos = out.len();
        put_u32_le(out, 0);
        if !self.arena.is_live(root) {
            return 0;
        }
        let (root_anc_dn, root_anc_vh) = self.arena.ancestor_inline_state(root);
        let mut states: SmallVec<[(bool, bool); 64]> = SmallVec::new();
        states.push((root_anc_dn, root_anc_vh));
        let mut cur = root;
        let mut depth = 0usize;
        let mut count = 0u32;
        loop {
            let (anc_dn, anc_vh) = states[depth];
            let own_flags = self.arena.inline_visibility_flags(cur);
            let (own_dn, own_vis) = self.arena.inline_visibility_own_state(cur);
            let eff_vh = own_vis.unwrap_or(anc_vh);
            let eff_hidden = anc_dn || own_dn || eff_vh;
            let vis = vis_byte(own_flags, eff_hidden);
            if self.write_record_body(cur, opts, vis, out) {
                count += 1;
            }
            let next_state = (anc_dn || own_dn, eff_vh);
            if depth + 1 == states.len() {
                states.push(next_state);
            } else {
                states[depth + 1] = next_state;
            }
            if let Some(child) = self.first_child(cur) {
                depth += 1;
                cur = child;
                continue;
            }
            loop {
                if let Some(sib) = self.next_sibling(cur) {
                    cur = sib;
                    break;
                }
                if cur == root {
                    patch_u32_le(out, count_pos, count);
                    return count as usize;
                }
                match self.parent(cur) {
                    Some(p) => {
                        cur = p;
                        depth = depth.saturating_sub(1);
                    }
                    None => {
                        patch_u32_le(out, count_pos, count);
                        return count as usize;
                    }
                }
            }
        }
    }

    /// **get_attr** — `Attr` frame: present byte + string value. Buffer reused.
    pub fn payload_get_attr(&self, node: NodeId, name: &str, out: &mut Vec<u8>) -> bool {
        begin_frame(out, PayloadKind::Attr, self.mutation_epoch);
        match self.node(node).and_then(|n| n.get_attr(name)) {
            Some(v) => {
                out.push(1);
                put_str(out, v);
                true
            }
            None => {
                out.push(0);
                put_str(out, "");
                false
            }
        }
    }

    /// **set_attr** — mutates through `Document::set_attribute` (bumps node
    /// wrapper version + document mutation epoch) and writes a `MutationAck`
    /// frame: ok byte + new node wrapper_version; header carries the new
    /// epoch. Returns whether the node was live.
    pub fn payload_set_attr(
        &mut self,
        node: NodeId,
        name: &str,
        value: &str,
        out: &mut Vec<u8>,
    ) -> bool {
        let ok = self.set_attribute(node, name, value);
        begin_frame(out, PayloadKind::MutationAck, self.mutation_epoch);
        out.push(ok as u8);
        put_uvarint(out, if ok { self.wrapper_version(node) as u64 } else { 0 });
        ok
    }

    /// **remove_attr** — mirror of `payload_set_attr` using
    /// `Document::remove_attribute`.
    pub fn payload_remove_attr(
        &mut self,
        node: NodeId,
        name: &str,
        out: &mut Vec<u8>,
    ) -> bool {
        let ok = self.remove_attribute(node, name);
        begin_frame(out, PayloadKind::MutationAck, self.mutation_epoch);
        out.push(ok as u8);
        put_uvarint(out, if ok { self.wrapper_version(node) as u64 } else { 0 });
        ok
    }

    /// **ensure** — `Handle` frame for `node`'s (ensured) wrapper handle.
    pub fn payload_ensure_handle(
        &self,
        node: NodeId,
        out: &mut Vec<u8>,
    ) -> Option<WrapperHandle> {
        let h = if self.arena.is_live(node) {
            self.ensure_wrapper_handle(node)
        } else {
            None
        };
        self.write_handle_frame(h, out);
        h
    }

    /// **children slice** — `HandleList` frame of children handles in
    /// document order. Returns count. No intermediate Vec.
    pub fn payload_children(&self, node: NodeId, out: &mut Vec<u8>) -> usize {
        begin_frame(out, PayloadKind::HandleList, self.mutation_epoch);
        let count_pos = out.len();
        put_u32_le(out, 0);
        let mut n = 0u32;
        let mut cur = self.first_child(node);
        while let Some(child) = cur {
            let h = self.ensure_wrapper_handle(child);
            put_handle(out, h);
            n += 1;
            cur = self.next_sibling(child);
        }
        patch_u32_le(out, count_pos, n);
        n as usize
    }

    /// **parent** — `Handle` frame; returns the parent handle (ensured).
    pub fn payload_parent(&self, node: NodeId, out: &mut Vec<u8>) -> Option<WrapperHandle> {
        let h = self.parent_handle(node);
        self.write_handle_frame(h, out);
        h
    }

    pub fn payload_first_child(
        &self,
        node: NodeId,
        out: &mut Vec<u8>,
    ) -> Option<WrapperHandle> {
        let h = self.first_child_handle(node);
        self.write_handle_frame(h, out);
        h
    }

    pub fn payload_last_child(
        &self,
        node: NodeId,
        out: &mut Vec<u8>,
    ) -> Option<WrapperHandle> {
        let h = self.last_child_handle(node);
        self.write_handle_frame(h, out);
        h
    }

    pub fn payload_next_sibling(
        &self,
        node: NodeId,
        out: &mut Vec<u8>,
    ) -> Option<WrapperHandle> {
        let h = self.next_sibling_handle(node);
        self.write_handle_frame(h, out);
        h
    }

    pub fn payload_prev_sibling(
        &self,
        node: NodeId,
        out: &mut Vec<u8>,
    ) -> Option<WrapperHandle> {
        let h = self.prev_sibling_handle(node);
        self.write_handle_frame(h, out);
        h
    }

    /// **querySelector** — first match in document order (`exclude_root`
    /// false includes `root`; true matches descendants only, i.e.
    /// `Element.querySelector`). `Handle` frame. Zero intermediate Vec.
    pub fn payload_query_selector(
        &self,
        root: NodeId,
        selector: &str,
        exclude_root: bool,
        out: &mut Vec<u8>,
    ) -> Result<Option<WrapperHandle>, SelectorError> {
        let selectors = match self.parse_selector_cached(selector) {
            Ok(s) => s,
            Err(e) => {
                out.clear();
                return Err(e);
            }
        };
        let found = self
            .first_match_cached(root, exclude_root, selector, &selectors)
            .and_then(|id| self.ensure_wrapper_handle(id));
        self.write_handle_frame(found, out);
        Ok(found)
    }

    /// **querySelectorAll** — `HandleList` frame of all matches in document
    /// order. `exclude_root=true` = descendants only (`Element.querySelectorAll`);
    /// `false` includes `root` if it matches. Handles minted on demand, no
    /// intermediate NodeId Vec (selector matching + handle ensure interleave
    /// in one traversal).
    pub fn payload_query_selector_all(
        &self,
        root: NodeId,
        selector: &str,
        exclude_root: bool,
        out: &mut Vec<u8>,
    ) -> Result<usize, SelectorError> {
        let selectors = match self.parse_selector_cached(selector) {
            Ok(s) => s,
            Err(e) => {
                out.clear();
                return Err(e);
            }
        };
        begin_frame(out, PayloadKind::HandleList, self.mutation_epoch);
        let count_pos = out.len();
        put_u32_le(out, 0);
        let mut n = 0u32;
        let results = self.selector_results_cached(root, exclude_root, selector, &selectors);
        for &id in results.iter() {
            if let Some(h) = self.ensure_wrapper_handle(id) {
                put_handle(out, Some(h));
                n += 1;
            }
        }
        patch_u32_le(out, count_pos, n);
        Ok(n as usize)
    }

    /// **text_content** — `Text` frame; `visible_only=false` matches
    /// `text_content_into`, `true` matches `collect_text_into` (inline
    /// visibility). Text is written directly into the payload buffer as UTF-8
    /// (no intermediate String). Returns whether `node` was live.
    pub fn payload_text_content(
        &self,
        node: NodeId,
        visible_only: bool,
        out: &mut Vec<u8>,
    ) -> bool {
        let live = self.arena.is_live(node);
        begin_frame(out, PayloadKind::Text, self.mutation_epoch);
        out.push(if visible_only { 1 } else { 0 });
        let len_pos = out.len();
        put_u32_le(out, 0);
        if live {
            let s = self.cached_text_string(node, visible_only);
            out.extend_from_slice(s.as_bytes());
            let len = s.len() as u32;
            patch_u32_le(out, len_pos, len);
        }
        live
    }

    /// **extraction snapshot** — `Extraction` frame. Streams attrs/links from
    /// the shared `walk_extract` into the payload buffer (no intermediate
    /// `ExtractionSnapshot` Vecs, no per-attr String clones); decoding yields
    /// an exact `ExtractionSnapshot` equal to `extraction_snapshot_with`.
    /// Returns `false` (buffer cleared) for a dead root.
    pub fn payload_extraction(
        &self,
        root: NodeId,
        opts: &ExtractionOptions,
        out: &mut Vec<u8>,
    ) -> bool {
        if !self.arena.is_live(root) {
            out.clear();
            return false;
        }
        begin_frame(out, PayloadKind::Extraction, self.mutation_epoch);
        put_u32_le(out, root.0);
        let ev_pos = out.len();
        put_u32_le(out, 0);
        let tn_pos = out.len();
        put_u32_le(out, 0);
        let hn_pos = out.len();
        put_u32_le(out, 0);
        let fact_pos = out.len();
        put_u32_le(out, 0);
        let (ev, tn, hn, text, facts) = {
            let mut sink = PayloadSink {
                out,
                link_scratch: String::new(),
                facts: 0,
            };
            let (ev, tn, hn, text) = self.walk_extraction_into(root, opts, &mut sink);
            (ev, tn, hn, text, sink.facts)
        };
        patch_u32_le(out, ev_pos, ev as u32);
        patch_u32_le(out, tn_pos, tn as u32);
        patch_u32_le(out, hn_pos, hn as u32);
        patch_u32_le(out, fact_pos, facts);
        put_str(out, &text);
        true
    }
}

struct PayloadSink<'b> {
    out: &'b mut Vec<u8>,
    link_scratch: String,
    facts: u32,
}

impl<'a, 'b> ExtractSink<'a> for PayloadSink<'b> {
    fn push_attr(&mut self, node: NodeId, tag: &'a str, name: &'a str, value: &'a str) {
        self.out.push(0);
        put_uvarint(self.out, node.0 as u64);
        put_str(self.out, tag);
        put_str(self.out, name);
        put_str(self.out, value);
        self.facts += 1;
    }

    fn push_link(
        &mut self,
        doc: &'a Document,
        node: NodeId,
        href: &'a str,
        include_text: bool,
        normalize: bool,
    ) {
        let resolved = doc.resolve_url_cow(href);
        if include_text {
            doc.collect_link_text_into(node, normalize, &mut self.link_scratch);
        } else {
            self.link_scratch.clear();
        }
        self.out.push(1);
        put_uvarint(self.out, node.0 as u64);
        put_str(self.out, href);
        match resolved {
            Some(r) => {
                self.out.push(1);
                put_str(self.out, r.as_ref());
            }
            None => self.out.push(0),
        }
        put_str(self.out, &self.link_scratch);
        self.facts += 1;
    }

    fn push_node(&mut self, _node: NodeId, _tag: &'a str, _depth: u16) {}
}
