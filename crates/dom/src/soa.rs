//! soa — Archetype-based Struct-of-Arrays node storage (readme.md §16.1).
//!
//! The DOM's structural state lives in flat "hot" columns (one contiguous
//! `Vec` per field, indexed by `NodeId = u32`), so parent/child/sibling
//! traversal never touches payload memory. Node payloads (element tag/attrs,
//! text, comments, doctypes) live in per-archetype dense payload arrays —
//! `text_content_array` for the Text archetype, `element_array` for the
//! Element archetype, etc. — mapped from the node's slot via
//! `archetype_slot_array`. Cold data (attribute lists, comment/doctype
//! strings) is therefore kept out of the traversal columns entirely.
//!
//! Index scheme: `NodeId(u32)` is a slot index into the hot columns, exactly
//! as before the refactor (arena identity is unchanged). Vacant slots are
//! recycled through `free_list`; dense payload slots are recycled through
//! per-archetype free lists. All traversal uses 32-bit indices with a
//! `NONE = u32::MAX` sentinel — never pointers.

use crate::arena::NodeData;
use crate::node::{Node, NodeFlags, NodeId};
use smallvec::SmallVec;

/// Sentinel for "no node" in the 32-bit index columns.
pub const NONE: u32 = u32::MAX;

/// KYVELIX-W447A: append with a caller-proven spare capacity (no capacity
/// branch). Used only by `alloc_parse`'s reserved fast path.
#[inline(always)]
unsafe fn push_unchecked<T>(v: &mut Vec<T>, x: T) {
    let len = v.len();
    debug_assert!(len < v.capacity());
    v.as_mut_ptr().add(len).write(x);
    v.set_len(len + 1);
}

/// Archetype tag for a node slot (the `node_type_array` column's element).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum NodeType {
    /// Recycled slot: no live node. Payload unreachable via `node()`.
    Vacant = 0,
    Element = 1,
    Text = 2,
    Comment = 3,
    Doctype = 4,
    DocumentFragment = 5,
    ProcessingInstruction = 6,
}

impl NodeType {
    fn of(data: &NodeData) -> Self {
        match data {
            NodeData::Element(_) => NodeType::Element,
            NodeData::Text(_) => NodeType::Text,
            NodeData::Comment(_) => NodeType::Comment,
            NodeData::Doctype { .. } => NodeType::Doctype,
            NodeData::DocumentFragment => NodeType::DocumentFragment,
            NodeData::ProcessingInstruction { .. } => NodeType::ProcessingInstruction,
        }
    }
}

/// Archetype-based SoA node store.
///
/// Hot columns are flat `Vec`s indexed by the `NodeId` slot; payload columns
/// are dense per-archetype `Vec`s indexed by `archetype_slot_array[slot]`.
/// The public field names (`node_type_array`, `parent_index_array`,
/// `text_content_array`, …) are the SoA column contract — read freely, but
/// mutate only through the methods so the column invariants hold.
#[derive(Debug, Default)]
pub struct DomStore {
    // ---- hot structural columns (indexed by NodeId slot) ----
    /// Archetype tag per slot (`NodeType::Vacant` marks recycled slots).
    pub node_type_array: Vec<NodeType>,
    /// Parent slot index (`NONE` when detached).
    pub parent_index_array: Vec<u32>,
    /// Child index lists per slot (the child column).
    pub children_array: Vec<SmallVec<[NodeId; 4]>>,
    /// Previous sibling slot index (`NONE` when first/none).
    pub prev_sibling_array: Vec<u32>,
    /// Next sibling slot index (`NONE` when last/none).
    pub next_sibling_array: Vec<u32>,
    /// `NodeFlags` bits per slot (KYVELIX-W471A: u8 — all 8 flag bits fit).
    pub flags_array: Vec<u8>,
    /// Style invalidation version per slot (§16.1 lazy-layout seam).
    pub style_version_array: Vec<u32>,
    /// Slot index into the node's archetype payload column.
    pub archetype_slot_array: Vec<u32>,
    /// KYVELIX-W393A: index of the node in its parent's `children_array`
    /// entry (0 when detached). Turns sibling bookkeeping and tail removal
    /// from O(children) scans into O(1)/O(tail) updates.
    pub child_index_array: Vec<u32>,
    /// KYVELIX-W393A: 1-based position of an element among its parent's
    /// element children (0 for non-elements/detached). Backs `:nth-child`,
    /// `:first-child`, `:last-child`, `:only-child` in O(1).
    pub element_index_array: Vec<u32>,
    /// KYVELIX-W393A: number of element children of a slot. Backs the
    /// `:nth-last-child` / `:last-child` / `:only-child` checks in O(1).
    pub element_count_array: Vec<u32>,
    /// KYVELIX-W568A: dead-prefix length of `children_array[slot]`. Removing
    /// the first child only advances this head (O(1)); `children()` returns
    /// the live tail slice `&v[head..]`. Tail removals clear+reset the head.
    /// Lazily grown sparse side column (missing slots = 0) so parsing pays
    /// no per-node memory/write cost.
    pub child_head_array: Vec<u32>,
    /// KYVELIX-W568A: absolute element-ordinal base of a slot (number of
    /// leading element children removed by O(1) head pops). Stored
    /// `element_index_array[child]` values are absolute (`base + relative`);
    /// the getter subtracts this base so head removals need no follower loop.
    /// Lazily grown sparse side column (missing slots = 0).
    pub element_base_array: Vec<u32>,
    /// KYVELIX-W421A: monotonic per-slot generation, bumped on `free`.
    /// A `NodeId` slot reused after free has a new generation, so wrapper
    /// handles captured against the old node resolve as stale. Starts at 1.
    pub slot_generation_array: Vec<u32>,
    /// KYVELIX-W421A: per-node wrapper-slot column — index into the
    /// document's `WrapperTable` (`NONE` when no live wrapper handle).
    /// Plain u32: Rust never retains a JS reference.
    pub wrapper_slot_array: Vec<u32>,
    /// KYVELIX-W421A: per-node wrapper version, bumped on structural/attr
    /// mutations so a lazily-created wrapper knows its cached state is stale.
    pub wrapper_version_array: Vec<u32>,

    // ---- bookkeeping ----
    /// Recycled slot indices (LIFO).
    free_list: Vec<u32>,
    /// KYVELIX-W447A: minimum spare capacity across the hot columns after
    /// `reserve_parse`; lets `alloc_parse` use unchecked column writes while
    /// the reserve lasts.
    hot_spare: usize,
    /// Recycled dense payload indices, per archetype.
    arch_free: [Vec<u32>; 7],
    /// KYVELIX-W460A: monotonic counter bumped by every low-level structural
    /// / attribute / text mutator (including direct `node_mut` borrows).
    /// `Document`'s scan cache keys on this so direct `DomStore` mutations
    /// invalidate cached queries/text/attr scans even without a Document
    /// epoch bump.
    mutation_seq: u64,

    // ---- archetype payload columns (dense; cold data lives here) ----
    /// Element archetype payloads (`NodeData::Element`).
    pub element_array: Vec<Node>,
    /// Text archetype payloads (`NodeData::Text`) — the hot text column.
    pub text_content_array: Vec<Node>,
    /// Comment archetype payloads (`NodeData::Comment`).
    pub comment_array: Vec<Node>,
    /// Doctype archetype payloads (`NodeData::Doctype`).
    pub doctype_array: Vec<Node>,
    /// DocumentFragment archetype payloads.
    pub fragment_array: Vec<Node>,
    /// ProcessingInstruction archetype payloads.
    pub pi_array: Vec<Node>,
}

impl DomStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// KYVELIX-W422A: bulk capacity pre-reserve from the input size estimate
    /// (count of `<` in the HTML source). Eliminates the per-column Vec
    /// growth reallocs during a full-document parse; semantics unchanged.
    pub fn reserve_parse(
        &mut self,
        slots: usize,
        elements: usize,
        texts: usize,
        comments: usize,
        doctypes: usize,
        pis: usize,
        fragments: usize,
    ) {
        self.node_type_array.reserve(slots);
        self.parent_index_array.reserve(slots);
        self.children_array.reserve(slots);
        self.prev_sibling_array.reserve(slots);
        self.next_sibling_array.reserve(slots);
        self.flags_array.reserve(slots);
        self.style_version_array.reserve(slots);
        self.archetype_slot_array.reserve(slots);
        self.child_index_array.reserve(slots);
        self.element_index_array.reserve(slots);
        self.element_count_array.reserve(slots);
        self.slot_generation_array.reserve(slots);
        self.wrapper_slot_array.reserve(slots);
        self.wrapper_version_array.reserve(slots);
        self.element_array.reserve(elements);
        self.text_content_array.reserve(texts);
        self.comment_array.reserve(comments);
        self.doctype_array.reserve(doctypes);
        self.pi_array.reserve(pis);
        self.fragment_array.reserve(fragments);
        let n = self.node_type_array.len();
        let mut spare = usize::MAX;
        for c in [
            self.node_type_array.capacity(),
            self.parent_index_array.capacity(),
            self.children_array.capacity(),
            self.prev_sibling_array.capacity(),
            self.next_sibling_array.capacity(),
            self.flags_array.capacity(),
            self.style_version_array.capacity(),
            self.archetype_slot_array.capacity(),
            self.child_index_array.capacity(),
            self.element_index_array.capacity(),
            self.element_count_array.capacity(),
            self.slot_generation_array.capacity(),
            self.wrapper_slot_array.capacity(),
            self.wrapper_version_array.capacity(),
        ] {
            spare = spare.min(c.saturating_sub(n));
        }
        self.hot_spare = spare;
    }

    /// KYVELIX-W428A: reset the store to an empty document while retaining
    /// every column/payload Vec's capacity (streaming partial/finish reuse).
    pub fn clear_retain_capacity(&mut self) {
        self.node_type_array.clear();
        self.parent_index_array.clear();
        self.children_array.clear();
        self.prev_sibling_array.clear();
        self.next_sibling_array.clear();
        self.flags_array.clear();
        self.style_version_array.clear();
        self.archetype_slot_array.clear();
        self.child_index_array.clear();
        self.element_index_array.clear();
        self.element_count_array.clear();
        self.child_head_array.clear();
        self.element_base_array.clear();
        self.slot_generation_array.clear();
        self.wrapper_slot_array.clear();
        self.wrapper_version_array.clear();
        self.free_list.clear();
        self.mutation_seq = 0;
        self.hot_spare = 0;
        for v in &mut self.arch_free {
            v.clear();
        }
        self.element_array.clear();
        self.text_content_array.clear();
        self.comment_array.clear();
        self.doctype_array.clear();
        self.fragment_array.clear();
        self.pi_array.clear();
    }

    /// Number of allocated slots (column length). Vacant slots included,
    /// matching the pre-SoA `arena.len()` semantics.
    pub fn len(&self) -> usize {
        self.node_type_array.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Number of live (non-vacant) nodes.
    pub fn live_count(&self) -> usize {
        self.len() - self.free_list.len()
    }

    /// Iterate all live node payloads in slot (NodeId) order.
    pub fn iter(&self) -> impl Iterator<Item = &Node> {
        (0..self.len() as u32).filter_map(move |i| self.node(NodeId(i)))
    }

    /// Archetype tag of a slot; `None` if out of bounds.
    pub fn node_type(&self, id: NodeId) -> Option<NodeType> {
        self.node_type_array.get(id.0 as usize).copied()
    }

    /// Borrow a node's payload; `None` for vacant or out-of-bounds slots.
    pub fn node(&self, id: NodeId) -> Option<&Node> {
        let slot = id.0 as usize;
        let kind = *self.node_type_array.get(slot)?;
        if kind == NodeType::Vacant {
            return None;
        }
        let dense = self.archetype_slot_array[slot] as usize;
        // KYVELIX-W393A: element payloads are the hot lookup; skip the
        // archetype dispatch match on that path.
        if kind == NodeType::Element {
            return self.element_array.get(dense);
        }
        self.payload_vec(kind).get(dense)
    }

    /// KYVELIX-W460A: low-level mutation counter (see field docs).
    #[inline]
    pub fn mutation_seq(&self) -> u64 {
        self.mutation_seq
    }

    #[inline]
    pub(crate) fn bump_mutation_seq(&mut self) {
        self.mutation_seq = self.mutation_seq.wrapping_add(1);
    }

    fn node_mut_raw(&mut self, id: NodeId) -> Option<&mut Node> {
        let slot = id.0 as usize;
        let kind = *self.node_type_array.get(slot)?;
        if kind == NodeType::Vacant {
            return None;
        }
        let dense = self.archetype_slot_array[slot] as usize;
        if kind == NodeType::Element {
            return self.element_array.get_mut(dense);
        }
        self.payload_vec_mut(kind).get_mut(dense)
    }

    /// Mutably borrow a node's payload; `None` for vacant or out-of-bounds.
    /// KYVELIX-W460A: any mutable borrow bumps `mutation_seq` eagerly (the
    /// caller may edit text/attrs through the returned `&mut Node`), so
    /// scan caches invalidate even for direct `DomStore` access.
    pub fn node_mut(&mut self, id: NodeId) -> Option<&mut Node> {
        if !self.is_live(id) {
            return None;
        }
        self.bump_mutation_seq();
        self.node_mut_raw(id)
    }

    /// Parent slot (`None` when detached, vacant, or out of bounds).
    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        let slot = id.0 as usize;
        if *self.node_type_array.get(slot)? == NodeType::Vacant {
            return None;
        }
        Some(NodeId(self.parent_index_array[slot]))
            .filter(|p| p.0 != NONE)
    }

    pub fn set_parent(&mut self, id: NodeId, parent: Option<NodeId>) {
        self.parent_index_array[id.0 as usize] = parent.map(|p| p.0).unwrap_or(NONE);
        self.bump_mutation_seq();
    }

    /// Child list of a slot; `None` for vacant or out-of-bounds slots.
    /// KYVELIX-W568A: excludes the dead prefix consumed by O(1) head pops.
    pub fn children(&self, id: NodeId) -> Option<&[NodeId]> {
        let slot = id.0 as usize;
        let v = self.children_array.get(slot)?;
        if self.child_head_array.is_empty() {
            return Some(v.as_slice());
        }
        let head = self.child_head_array.get(slot).copied().unwrap_or(0) as usize;
        if head == 0 {
            Some(v.as_slice())
        } else {
            v.get(head..)
        }
    }

    #[inline]
    fn child_head_of(&self, p: usize) -> u32 {
        self.child_head_array.get(p).copied().unwrap_or(0)
    }

    #[inline]
    fn set_child_head(&mut self, p: usize, v: u32) {
        if v == 0 {
            if let Some(h) = self.child_head_array.get_mut(p) {
                *h = 0;
            }
            return;
        }
        if self.child_head_array.len() <= p {
            self.child_head_array.resize(p + 1, 0);
        }
        self.child_head_array[p] = v;
    }

    /// Append a child to a slot's child list (does NOT touch sibling
    /// columns or the child's parent — callers maintain the full invariant).
    /// The child's `child_index` column is maintained here.
    pub fn push_child(&mut self, parent: NodeId, child: NodeId) {
        self.bump_mutation_seq();
        let p = parent.0 as usize;
        let idx = self.children_array[p].len();
        self.children_array[p].push(child);
        if let Some(slot) = self.child_index_array.get_mut(child.0 as usize) {
            *slot = idx as u32;
        }
        // KYVELIX-W421A: child list changed -> wrapper state stale.
        self.bump_wrapper_version(parent);
        self.bump_wrapper_version(child);
    }

    /// Remove a child from a slot's child list. `child_index` columns of
    /// the nodes that shift down are re-derived (O(children)).
    pub fn retain_children(&mut self, parent: NodeId, keep: impl Fn(NodeId) -> bool) {
        self.bump_mutation_seq();
        let p = parent.0 as usize;
        let head = self.child_head_of(p) as usize;
        let mut kept: SmallVec<[NodeId; 4]> = SmallVec::new();
        for &c in self.children_array[p][head..].iter() {
            if keep(c) {
                kept.push(c);
            }
        }
        self.children_array[p] = kept;
        self.set_child_head(p, 0);
        for i in 0..self.children_array[p].len() {
            let c = self.children_array[p][i].0 as usize;
            self.child_index_array[c] = i as u32;
        }
        self.bump_wrapper_version(parent);
    }

    /// KYVELIX-W79A: splice `child` into a slot's child list at `idx`
    /// (append when `idx` is past the end). Sibling columns are the
    /// caller's responsibility; `child_index` columns are maintained here.
    pub fn insert_child_at(&mut self, parent: NodeId, idx: usize, child: NodeId) {
        self.bump_mutation_seq();
        let p = parent.0 as usize;
        let head = self.child_head_of(p) as usize;
        let live_len = self.children_array[p].len().saturating_sub(head);
        let idx = idx.min(live_len);
        let abs = head + idx;
        self.children_array[p].insert(abs, child);
        self.child_index_array[child.0 as usize] = abs as u32;
        for i in abs + 1..self.children_array[p].len() {
            let c = self.children_array[p][i].0 as usize;
            self.child_index_array[c] += 1;
        }
        self.bump_wrapper_version(parent);
        self.bump_wrapper_version(child);
    }

    /// KYVELIX-W393A: remove the child at `idx` from a slot's child list,
    /// healing the `child_index` columns of the following siblings.
    /// KYVELIX-W568A: head removals (`idx == 0`) advance a dead-prefix head
    /// instead of shifting the vector + every follower column (O(1)).
    pub fn remove_child_at(&mut self, parent: NodeId, idx: usize) -> Option<NodeId> {
        self.bump_mutation_seq();
        let p = parent.0 as usize;
        let mut head = self.child_head_of(p) as usize;
        let live_len = self.children_array[p].len().saturating_sub(head);
        if idx >= live_len {
            return None;
        }
        let child;
        if idx == 0 {
            child = self.children_array[p][head];
            head += 1;
            if head >= self.children_array[p].len() {
                self.children_array[p].clear();
                self.set_child_head(p, 0);
            } else if head >= 64 && head * 2 >= self.children_array[p].len() {
                // Amortized O(1): compact the dead prefix when it reaches
                // half the backing list so repeated head-pop + push cannot
                // grow the vector without bound.
                let len = self.children_array[p].len();
                self.children_array[p].copy_within(head.., 0);
                self.children_array[p].truncate(len - head);
                for i in 0..self.children_array[p].len() {
                    let c = self.children_array[p][i].0 as usize;
                    self.child_index_array[c] = i as u32;
                }
                self.set_child_head(p, 0);
            } else {
                self.set_child_head(p, head as u32);
            }
        } else {
            let abs = head + idx;
            child = self.children_array[p].remove(abs);
            for i in abs..self.children_array[p].len() {
                let c = self.children_array[p][i].0 as usize;
                self.child_index_array[c] -= 1;
            }
        }
        if let Some(slot) = self.child_index_array.get_mut(child.0 as usize) {
            *slot = 0;
        }
        self.bump_wrapper_version(parent);
        self.bump_wrapper_version(child);
        Some(child)
    }

    /// KYVELIX-W393A: index of `id` in its parent's child list (0 when
    /// detached — detached nodes are not in any children column).
    /// KYVELIX-W568A: relative to the parent's live head offset.
    pub fn child_index(&self, id: NodeId) -> u32 {
        let slot = id.0 as usize;
        let abs = self.child_index_array.get(slot).copied().unwrap_or(0);
        let parent = self.parent_index_array.get(slot).copied().unwrap_or(NONE);
        if parent == NONE || self.child_head_array.is_empty() {
            // Direct column-level push_child callers may not set parent;
            // preserve the raw stored index for them (detached nodes are
            // always zeroed on removal/free, so 0 for real detached nodes).
            return abs;
        }
        let head = self
            .child_head_array
            .get(parent as usize)
            .copied()
            .unwrap_or(0);
        abs.saturating_sub(head)
    }

    /// Raw absolute child position setter (internal column maintenance).
    pub fn set_child_index(&mut self, id: NodeId, idx: u32) {
        if let Some(slot) = self.child_index_array.get_mut(id.0 as usize) {
            *slot = idx;
        }
        self.bump_mutation_seq();
    }

    /// KYVELIX-W393A: 1-based position among the parent's element children
    /// (0 for non-elements and detached nodes).
    /// KYVELIX-W568A: stored absolute ordinals minus the parent's O(1) base.
    pub fn element_index(&self, id: NodeId) -> u32 {
        let slot = id.0 as usize;
        let stored = self.element_index_array.get(slot).copied().unwrap_or(0);
        if stored == 0 {
            return 0;
        }
        let parent = self.parent_index_array.get(slot).copied().unwrap_or(NONE);
        if parent == NONE {
            return 0;
        }
        let base = self
            .element_base_array
            .get(parent as usize)
            .copied()
            .unwrap_or(0);
        stored.saturating_sub(base)
    }

    /// KYVELIX-W568A: absolute element-ordinal base of a parent slot.
    pub fn element_base(&self, id: NodeId) -> u32 {
        self.element_base_array
            .get(id.0 as usize)
            .copied()
            .unwrap_or(0)
    }

    /// KYVELIX-W568A: mutate the absolute element-ordinal base (head pops).
    pub fn set_element_base(&mut self, id: NodeId, base: u32) {
        let s = id.0 as usize;
        if base == 0 {
            if let Some(slot) = self.element_base_array.get_mut(s) {
                *slot = 0;
            }
        } else {
            if self.element_base_array.len() <= s {
                self.element_base_array.resize(s + 1, 0);
            }
            self.element_base_array[s] = base;
        }
        self.bump_mutation_seq();
    }

    /// Raw absolute element ordinal setter (internal column maintenance).
    pub fn set_element_index(&mut self, id: NodeId, idx: u32) {
        if let Some(slot) = self.element_index_array.get_mut(id.0 as usize) {
            *slot = idx;
        }
        self.bump_mutation_seq();
    }

    /// KYVELIX-W393A: number of element children of `id`.
    pub fn element_count(&self, id: NodeId) -> u32 {
        self.element_count_array.get(id.0 as usize).copied().unwrap_or(0)
    }

    pub fn set_element_count(&mut self, id: NodeId, n: u32) {
        if let Some(slot) = self.element_count_array.get_mut(id.0 as usize) {
            *slot = n;
        }
        self.bump_mutation_seq();
    }

    /// KYVELIX-W421A: current generation of a live slot (`None` when vacant
    /// or out of bounds). Bumped by `free`, so a handle captured against a
    /// prior occupant can never resolve to the reused slot.
    pub fn slot_generation(&self, id: NodeId) -> Option<u32> {
        let slot = id.0 as usize;
        if *self.node_type_array.get(slot)? == NodeType::Vacant {
            return None;
        }
        self.slot_generation_array.get(slot).copied()
    }

    /// True when the slot holds a live node (in bounds, not vacant).
    pub fn is_live(&self, id: NodeId) -> bool {
        self.node_type_array
            .get(id.0 as usize)
            .map(|k| *k != NodeType::Vacant)
            .unwrap_or(false)
    }

    /// KYVELIX-W421A: raw per-node wrapper-slot column (`NONE` if none).
    pub fn wrapper_slot(&self, id: NodeId) -> u32 {
        self.wrapper_slot_array
            .get(id.0 as usize)
            .copied()
            .unwrap_or(NONE)
    }

    pub fn set_wrapper_slot(&mut self, id: NodeId, slot: u32) {
        if let Some(s) = self.wrapper_slot_array.get_mut(id.0 as usize) {
            *s = slot;
        }
    }

    /// KYVELIX-W421A: per-node wrapper version (0 for fresh nodes).
    pub fn wrapper_version(&self, id: NodeId) -> u32 {
        self.wrapper_version_array
            .get(id.0 as usize)
            .copied()
            .unwrap_or(0)
    }

    /// KYVELIX-W421A: bump the node's wrapper version (saturating wrap to
    /// avoid returning to 0 on 2^32 mutations). No-op for vacant/ghost ids.
    pub fn bump_wrapper_version(&mut self, id: NodeId) -> u32 {
        let slot = id.0 as usize;
        if !self.is_live(id) {
            return 0;
        }
        let v = &mut self.wrapper_version_array[slot];
        *v = v.wrapping_add(1);
        if *v == 0 {
            *v = 1;
        }
        *v
    }

    pub fn first_child(&self, id: NodeId) -> Option<NodeId> {
        self.children(id)?.first().copied()
    }

    pub fn last_child(&self, id: NodeId) -> Option<NodeId> {
        self.children(id)?.last().copied()
    }

    pub fn child_count(&self, id: NodeId) -> Option<usize> {
        self.children(id).map(|c| c.len())
    }

    pub fn prev_sibling(&self, id: NodeId) -> Option<NodeId> {
        let slot = id.0 as usize;
        if *self.node_type_array.get(slot)? == NodeType::Vacant {
            return None;
        }
        Some(NodeId(self.prev_sibling_array[slot])).filter(|p| p.0 != NONE)
    }

    pub fn next_sibling(&self, id: NodeId) -> Option<NodeId> {
        let slot = id.0 as usize;
        if *self.node_type_array.get(slot)? == NodeType::Vacant {
            return None;
        }
        Some(NodeId(self.next_sibling_array[slot])).filter(|p| p.0 != NONE)
    }

    pub fn set_prev_sibling(&mut self, id: NodeId, sibling: Option<NodeId>) {
        self.prev_sibling_array[id.0 as usize] = sibling.map(|s| s.0).unwrap_or(NONE);
        self.bump_mutation_seq();
    }

    pub fn set_next_sibling(&mut self, id: NodeId, sibling: Option<NodeId>) {
        self.next_sibling_array[id.0 as usize] = sibling.map(|s| s.0).unwrap_or(NONE);
        self.bump_mutation_seq();
    }

    /// `NodeFlags` bits of a slot (empty for vacant/out-of-bounds).
    pub fn flags(&self, id: NodeId) -> NodeFlags {
        NodeFlags::from_bits_truncate(
            self.flags_array.get(id.0 as usize).copied().unwrap_or(0) as u32,
        )
    }

    pub fn set_flags(&mut self, id: NodeId, flags: NodeFlags) {
        self.flags_array[id.0 as usize] = flags.bits() as u8;
        self.bump_mutation_seq();
    }

    /// Style invalidation version of a slot (§16.1 seam; bumped by
    /// `bump_style_version` when the node's style-affecting state changes).
    pub fn style_version(&self, id: NodeId) -> u32 {
        self.style_version_array.get(id.0 as usize).copied().unwrap_or(0)
    }

    pub fn bump_style_version(&mut self, id: NodeId) -> u32 {
        self.bump_mutation_seq();
        let mut fallback = 0u32;
        let v = self
            .style_version_array
            .get_mut(id.0 as usize)
            .unwrap_or(&mut fallback);
        *v = v.wrapping_add(1);
        let out = *v;
        // KYVELIX-W410A/W440A: a manual style-version bump also drops the
        // cached inline-visibility flags for this element (attribute writes
        // already clear the cache valid bit in `ElementData`).
        if let Some(elem) = self.node_mut_raw(id).and_then(|n| n.data.as_element_mut()) {
            elem.invalidate_inline_vis();
        }
        out
    }

    /// Allocate a node slot for `payload` and return its `NodeId`.
    /// The archetype is derived from the payload's `NodeData` variant.
    /// Recycled slots are reset to fresh structural state.
    pub fn alloc(&mut self, payload: Node) -> NodeId {
        let kind = NodeType::of(&payload.data);
        let slot = match self.free_list.pop() {
            Some(s) => {
                let i = s as usize;
                self.node_type_array[i] = kind;
                self.parent_index_array[i] = NONE;
                self.children_array[i] = SmallVec::new();
                self.prev_sibling_array[i] = NONE;
                self.next_sibling_array[i] = NONE;
                self.flags_array[i] = 0;
                self.style_version_array[i] = 0;
                self.child_index_array[i] = 0;
                self.element_index_array[i] = 0;
                self.element_count_array[i] = 0;
                if let Some(h) = self.child_head_array.get_mut(i) {
                    *h = 0;
                }
                if let Some(b) = self.element_base_array.get_mut(i) {
                    *b = 0;
                }
                // KYVELIX-W421A: keep the bumped generation from `free`,
                // clear the wrapper slot/version (fresh node identity).
                self.wrapper_slot_array[i] = NONE;
                self.wrapper_version_array[i] = 0;
                s
            }
            None => {
                let s = self.node_type_array.len() as u32;
                self.node_type_array.push(kind);
                self.parent_index_array.push(NONE);
                self.children_array.push(SmallVec::new());
                self.prev_sibling_array.push(NONE);
                self.next_sibling_array.push(NONE);
                self.flags_array.push(0);
                self.style_version_array.push(0);
                self.archetype_slot_array.push(0);
                self.child_index_array.push(0);
                self.element_index_array.push(0);
                self.element_count_array.push(0);
                self.slot_generation_array.push(1);
                self.wrapper_slot_array.push(NONE);
                self.wrapper_version_array.push(0);
                s
            }
        };
        let dense = match self.arch_free[kind as usize].pop() {
            Some(d) => {
                self.payload_vec_mut(kind)[d as usize] = payload;
                d
            }
            None => {
                let vec = self.payload_vec_mut(kind);
                vec.push(payload);
                (vec.len() - 1) as u32
            }
        };
        self.archetype_slot_array[slot as usize] = dense;
        self.hot_spare = self.hot_spare.saturating_sub(1);
        NodeId(slot)
    }

    /// KYVELIX-W447A: parser fast allocation — the parser never frees nodes
    /// and always starts from a cleared arena, so the free lists are empty
    /// and the archetype is known. Same column invariants as `alloc`.
    pub(crate) fn alloc_parse(&mut self, kind: NodeType, payload: Node) -> NodeId {
        let s = self.node_type_array.len() as u32;
        let payload_spare = match kind {
            NodeType::Element => self.element_array.len() < self.element_array.capacity(),
            NodeType::Text => self.text_content_array.len() < self.text_content_array.capacity(),
            NodeType::Comment => self.comment_array.len() < self.comment_array.capacity(),
            NodeType::Doctype => self.doctype_array.len() < self.doctype_array.capacity(),
            NodeType::DocumentFragment => self.fragment_array.len() < self.fragment_array.capacity(),
            NodeType::ProcessingInstruction => self.pi_array.len() < self.pi_array.capacity(),
            NodeType::Vacant => unreachable!("vacant slots have no payload column"),
        };
        if self.hot_spare > 0 && payload_spare {
            let len = s as usize;
            // SAFETY: `hot_spare` is the minimum spare capacity across all
            // hot columns (maintained by reserve_parse/alloc/alloc_parse),
            // and `payload_spare` checked the target payload column.
            unsafe {
                *self.node_type_array.as_mut_ptr().add(len) = kind;
                *self.parent_index_array.as_mut_ptr().add(len) = NONE;
                std::ptr::write(self.children_array.as_mut_ptr().add(len), SmallVec::new());
                *self.prev_sibling_array.as_mut_ptr().add(len) = NONE;
                *self.next_sibling_array.as_mut_ptr().add(len) = NONE;
                *self.flags_array.as_mut_ptr().add(len) = 0;
                *self.style_version_array.as_mut_ptr().add(len) = 0;
                *self.archetype_slot_array.as_mut_ptr().add(len) = 0;
                *self.child_index_array.as_mut_ptr().add(len) = 0;
                *self.element_index_array.as_mut_ptr().add(len) = 0;
                *self.element_count_array.as_mut_ptr().add(len) = 0;
                *self.slot_generation_array.as_mut_ptr().add(len) = 1;
                *self.wrapper_slot_array.as_mut_ptr().add(len) = NONE;
                *self.wrapper_version_array.as_mut_ptr().add(len) = 0;
                self.node_type_array.set_len(len + 1);
                self.parent_index_array.set_len(len + 1);
                self.children_array.set_len(len + 1);
                self.prev_sibling_array.set_len(len + 1);
                self.next_sibling_array.set_len(len + 1);
                self.flags_array.set_len(len + 1);
                self.style_version_array.set_len(len + 1);
                self.archetype_slot_array.set_len(len + 1);
                self.child_index_array.set_len(len + 1);
                self.element_index_array.set_len(len + 1);
                self.element_count_array.set_len(len + 1);
                self.slot_generation_array.set_len(len + 1);
                self.wrapper_slot_array.set_len(len + 1);
                self.wrapper_version_array.set_len(len + 1);
            }
            let vec = match kind {
                NodeType::Element => &mut self.element_array,
                NodeType::Text => &mut self.text_content_array,
                NodeType::Comment => &mut self.comment_array,
                NodeType::Doctype => &mut self.doctype_array,
                NodeType::DocumentFragment => &mut self.fragment_array,
                NodeType::ProcessingInstruction => &mut self.pi_array,
                NodeType::Vacant => unreachable!("vacant slots have no payload column"),
            };
            let dense = vec.len() as u32;
            unsafe { push_unchecked(vec, payload); }
            self.archetype_slot_array[s as usize] = dense;
            self.hot_spare -= 1;
            return NodeId(s);
        }
        self.node_type_array.push(kind);
        self.parent_index_array.push(NONE);
        self.children_array.push(SmallVec::new());
        self.prev_sibling_array.push(NONE);
        self.next_sibling_array.push(NONE);
        self.flags_array.push(0);
        self.style_version_array.push(0);
        self.archetype_slot_array.push(0);
        self.child_index_array.push(0);
        self.element_index_array.push(0);
        self.element_count_array.push(0);
        self.slot_generation_array.push(1);
        self.wrapper_slot_array.push(NONE);
        self.wrapper_version_array.push(0);
        let vec = match kind {
            NodeType::Element => &mut self.element_array,
            NodeType::Text => &mut self.text_content_array,
            NodeType::Comment => &mut self.comment_array,
            NodeType::Doctype => &mut self.doctype_array,
            NodeType::DocumentFragment => &mut self.fragment_array,
            NodeType::ProcessingInstruction => &mut self.pi_array,
            NodeType::Vacant => unreachable!("vacant slots have no payload column"),
        };
        vec.push(payload);
        let dense = (vec.len() - 1) as u32;
        self.archetype_slot_array[s as usize] = dense;
        self.hot_spare = self.hot_spare.saturating_sub(1);
        NodeId(s)
    }

    /// Free a node slot: mark it vacant and recycle both the slot and its
    /// dense payload index. Double-free of an already-vacant slot is a
    /// no-op. The detached node's payload stays in its archetype column
    /// (unreachable via `node()`) until the dense index is reused.
    pub fn free(&mut self, id: NodeId) {
        let slot = id.0 as usize;
        let Some(kind) = self.node_type_array.get(slot).copied() else {
            return;
        };
        if kind == NodeType::Vacant {
            return;
        }
        self.bump_mutation_seq();
        let dense = self.archetype_slot_array[slot];
        self.arch_free[kind as usize].push(dense);
        self.node_type_array[slot] = NodeType::Vacant;
        self.parent_index_array[slot] = NONE;
        self.children_array[slot] = SmallVec::new();
        self.prev_sibling_array[slot] = NONE;
        self.next_sibling_array[slot] = NONE;
        self.flags_array[slot] = 0;
        self.style_version_array[slot] = 0;
        self.child_index_array[slot] = 0;
        self.element_index_array[slot] = 0;
        self.element_count_array[slot] = 0;
        if let Some(h) = self.child_head_array.get_mut(slot) {
            *h = 0;
        }
        if let Some(b) = self.element_base_array.get_mut(slot) {
            *b = 0;
        }
        // KYVELIX-W421A: new generation invalidates handles to this node;
        // wrapper slot/version reset for the fresh identity.
        let g = self.slot_generation_array[slot].wrapping_add(1);
        self.slot_generation_array[slot] = if g == 0 { 1 } else { g };
        self.wrapper_slot_array[slot] = NONE;
        self.wrapper_version_array[slot] = 0;
        self.free_list.push(id.0);
    }

    /// True when every hot column has the same length as the slot count
    /// (the column-consistency invariant; vacated slots keep their length).
    pub fn columns_aligned(&self) -> bool {
        let n = self.node_type_array.len();
        self.parent_index_array.len() == n
            && self.children_array.len() == n
            && self.prev_sibling_array.len() == n
            && self.next_sibling_array.len() == n
            && self.flags_array.len() == n
            && self.style_version_array.len() == n
            && self.archetype_slot_array.len() == n
            && self.child_index_array.len() == n
            && self.element_index_array.len() == n
            && self.element_count_array.len() == n
            && self.child_head_array.len() <= n
            && self.element_base_array.len() <= n
            && self.slot_generation_array.len() == n
            && self.wrapper_slot_array.len() == n
            && self.wrapper_version_array.len() == n
    }

    fn payload_vec(&self, kind: NodeType) -> &Vec<Node> {
        match kind {
            NodeType::Element => &self.element_array,
            NodeType::Text => &self.text_content_array,
            NodeType::Comment => &self.comment_array,
            NodeType::Doctype => &self.doctype_array,
            NodeType::DocumentFragment => &self.fragment_array,
            NodeType::ProcessingInstruction => &self.pi_array,
            NodeType::Vacant => unreachable!("vacant slots have no payload column"),
        }
    }

    fn payload_vec_mut(&mut self, kind: NodeType) -> &mut Vec<Node> {
        match kind {
            NodeType::Element => &mut self.element_array,
            NodeType::Text => &mut self.text_content_array,
            NodeType::Comment => &mut self.comment_array,
            NodeType::Doctype => &mut self.doctype_array,
            NodeType::DocumentFragment => &mut self.fragment_array,
            NodeType::ProcessingInstruction => &mut self.pi_array,
            NodeType::Vacant => unreachable!("vacant slots have no payload column"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::ElementData;

    fn elem(tag: &str) -> Node {
        Node::element(tag)
    }

    fn text(data: &str) -> Node {
        Node::text(data)
    }

    #[test]
    fn alloc_assigns_sequential_slots_and_archetypes() {
        let mut store = DomStore::new();
        let a = store.alloc(elem("div"));
        let b = store.alloc(text("hi"));
        let c = store.alloc(Node::comment("c"));
        assert_eq!(a, NodeId(0));
        assert_eq!(b, NodeId(1));
        assert_eq!(c, NodeId(2));
        assert_eq!(store.node_type(a), Some(NodeType::Element));
        assert_eq!(store.node_type(b), Some(NodeType::Text));
        assert_eq!(store.node_type(c), Some(NodeType::Comment));
        assert_eq!(store.element_array.len(), 1);
        assert_eq!(store.text_content_array.len(), 1);
        assert_eq!(store.comment_array.len(), 1);
        assert!(store.columns_aligned());
        assert_eq!(store.live_count(), 3);
    }

    #[test]
    fn payload_round_trip_per_archetype() {
        let mut store = DomStore::new();
        let e = store.alloc(elem("span"));
        let t = store.alloc(text("hello"));
        let d = store.alloc(Node::doctype("html", "", ""));
        assert_eq!(store.node(e).unwrap().tag_name(), Some("span"));
        assert_eq!(store.node(t).unwrap().data.as_text(), Some("hello"));
        assert!(matches!(
            store.node(d).unwrap().data,
            NodeData::Doctype { .. }
        ));
        // node_mut round trip
        store.node_mut(e).unwrap().set_attr("id", "x");
        assert_eq!(store.node(e).unwrap().get_attr("id"), Some("x"));
    }

    #[test]
    fn free_then_realloc_reuses_slot_with_fresh_state() {
        let mut store = DomStore::new();
        let a = store.alloc(elem("div"));
        let b = store.alloc(text("keep"));
        store.set_parent(a, Some(b));
        store.push_child(b, a);
        store.set_flags(a, NodeFlags::CONNECTED);
        store.bump_style_version(a);
        store.free(a);
        // Vacant: unreachable, not counted as live.
        assert_eq!(store.node_type(a), Some(NodeType::Vacant));
        assert!(store.node(a).is_none());
        assert!(store.parent(a).is_none());
        assert_eq!(store.live_count(), 1);
        assert_eq!(store.len(), 2);
        // Realloc: slot 0 comes back (LIFO free list), fresh state.
        let c = store.alloc(elem("p"));
        assert_eq!(c, a);
        assert!(store.parent(c).is_none());
        assert_eq!(store.flags(c), NodeFlags::empty());
        assert_eq!(store.style_version(c), 0);
        assert_eq!(store.node(c).unwrap().tag_name(), Some("p"));
        // Dense payload slot reused, not grown.
        assert_eq!(store.element_array.len(), 1);
        assert_eq!(store.live_count(), 2);
        // Double free is a no-op (b is live; the second call changes nothing).
        store.free(b);
        assert_eq!(store.live_count(), 1);
        store.free(b);
        assert_eq!(store.live_count(), 1);
    }

    #[test]
    fn free_reuse_across_archetypes_keeps_dense_columns_exact() {
        let mut store = DomStore::new();
        let e1 = store.alloc(elem("a"));
        let t1 = store.alloc(text("t1"));
        let e2 = store.alloc(elem("b"));
        let t2 = store.alloc(text("t2"));
        store.free(e1);
        store.free(t1);
        // Reuse (LIFO): the element takes t1's slot, the text takes e1's
        // slot — archetype routing follows the slot's NEW kind.
        let e3 = store.alloc(elem("c"));
        let t3 = store.alloc(text("t3"));
        assert_eq!(e3, t1);
        assert_eq!(t3, e1);
        assert_eq!(store.node(e3).unwrap().tag_name(), Some("c"));
        assert_eq!(store.node(t3).unwrap().data.as_text(), Some("t3"));
        // Untouched nodes still resolve to their own payloads.
        assert_eq!(store.node(e2).unwrap().tag_name(), Some("b"));
        assert_eq!(store.node(t2).unwrap().data.as_text(), Some("t2"));
        assert_eq!(store.element_array.len(), 2);
        assert_eq!(store.text_content_array.len(), 2);
        assert_eq!(store.live_count(), 4);
    }

    #[test]
    fn column_lengths_stay_consistent() {
        let mut store = DomStore::new();
        for i in 0..50 {
            let kind = if i % 2 == 0 { elem("div") } else { text("x") };
            store.alloc(kind);
        }
        assert!(store.columns_aligned());
        for i in 0..25 {
            store.free(NodeId(i * 2));
        }
        assert!(store.columns_aligned());
        assert_eq!(store.len(), 50);
        assert_eq!(store.live_count(), 25);
    }

    #[test]
    fn sibling_and_child_columns_agree_with_children_list() {
        // Tree-shape equivalence: a linked sibling walk over
        // first_child/next_sibling must yield exactly the children list.
        let mut store = DomStore::new();
        let root = store.alloc(elem("ul"));
        let kids: Vec<NodeId> = (0..5).map(|i| store.alloc(text(&format!("k{i}")))).collect();
        let mut prev = None;
        for &k in &kids {
            store.set_parent(k, Some(root));
            store.set_prev_sibling(k, prev);
            if let Some(p) = prev {
                store.set_next_sibling(p, Some(k));
            }
            store.push_child(root, k);
            prev = Some(k);
        }
        // Walk the sibling chain.
        let mut chain = Vec::new();
        let mut cur = store.first_child(root);
        while let Some(c) = cur {
            chain.push(c);
            cur = store.next_sibling(c);
        }
        assert_eq!(chain, kids);
        // Backwards walk agrees too.
        let mut back = Vec::new();
        let mut cur = store.last_child(root);
        while let Some(c) = cur {
            back.push(c);
            cur = store.prev_sibling(c);
        }
        back.reverse();
        assert_eq!(back, kids);
        // Parent column agrees for every child.
        for &k in &kids {
            assert_eq!(store.parent(k), Some(root));
        }
    }

    #[test]
    fn iter_yields_live_payloads_in_slot_order() {
        let mut store = DomStore::new();
        let a = store.alloc(elem("a"));
        let b = store.alloc(text("b"));
        let c = store.alloc(elem("c"));
        store.free(b);
        let tags: Vec<Option<&str>> = store.iter().map(|n| n.tag_name()).collect();
        assert_eq!(tags, vec![Some("a"), Some("c")]);
        assert_eq!(store.live_count(), 2);
        // The freed slot's payload is not observable through node() either.
        assert!(store.node(b).is_none());
        assert_eq!(store.node(a).unwrap().tag_name(), Some("a"));
        assert_eq!(store.node(c).unwrap().tag_name(), Some("c"));
    }

    #[test]
    fn style_version_bumps_per_node() {
        let mut store = DomStore::new();
        let a = store.alloc(elem("div"));
        let b = store.alloc(elem("span"));
        assert_eq!(store.style_version(a), 0);
        assert_eq!(store.bump_style_version(a), 1);
        assert_eq!(store.bump_style_version(a), 2);
        assert_eq!(store.style_version(a), 2);
        assert_eq!(store.style_version(b), 0);
    }

    #[test]
    fn out_of_bounds_and_vacant_accessors_are_safe() {
        let mut store = DomStore::new();
        let ghost = NodeId(999);
        assert!(store.node(ghost).is_none());
        assert!(store.node_mut(ghost).is_none());
        assert!(store.parent(ghost).is_none());
        assert!(store.children(ghost).is_none());
        assert!(store.node_type(ghost).is_none());
        assert_eq!(store.flags(ghost), NodeFlags::empty());
        assert_eq!(store.style_version(ghost), 0);
        let a = store.alloc(elem("div"));
        store.free(a);
        assert!(store.next_sibling(a).is_none());
        assert!(store.prev_sibling(a).is_none());
        assert!(store.first_child(a).is_none());
    }

    #[test]
    fn fragment_and_doctype_archetypes_route() {
        let mut store = DomStore::new();
        let f = store.alloc(Node::new(NodeData::DocumentFragment));
        let d = store.alloc(Node::doctype("html", "pub", "sys"));
        assert!(matches!(store.node(f).unwrap().data, NodeData::DocumentFragment));
        assert!(matches!(store.node(d).unwrap().data, NodeData::Doctype { .. }));
        assert_eq!(store.fragment_array.len(), 1);
        assert_eq!(store.doctype_array.len(), 1);
        // Element data with namespace still routes to the element column.
        let mut ed = ElementData::from_tag_name("svg".to_string());
        ed.namespace = Some(crate::name_str::NameStr::from_str("http://www.w3.org/2000/svg"));
        let ns = store.alloc(Node::new(NodeData::Element(ed)));
        assert_eq!(store.node_type(ns), Some(NodeType::Element));
        assert_eq!(store.element_array.len(), 1);
    }
}
