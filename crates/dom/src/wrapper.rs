//! KYVELIX-W421A — generation-checked lazy-wrapper handle table.
//!
//! The Rust DOM arena (`DomStore`) owns every node; JavaScript engines
//! (QuickJS / JSC) create their wrapper objects **on demand** and record the
//! mapping `WrapperHandle -> JS object` on their own side (WeakMap /
//! FinalizationRegistry). This module stores **no JS references** — every
//! field is a plain integer/bool, so:
//!
//! * Rust memory is independent of JS GC liveness (releasing a handle never
//!   needs a JS callback; dropping a JS wrapper can call `release`).
//! * A handle is just `(slot: u32, generation: u32)` — 8 bytes, `Copy`.
//!   Generation is monotonic per handle-table slot and is bumped on release,
//!   so a stale handle (from a collected wrapper or a freed node) resolves to
//!   `None` instead of aliasing a reused node.
//! * The per-node `wrapper_slot_array` column lets `wrapper_handle(node)`
//!   find an existing handle in O(1) without a JS-side lookup, preserving
//!   object identity (`el1 === el2` for the same node) across bridge calls.
//! * The per-node `wrapper_version_array` column is bumped on structural and
//!   attribute mutations; backends can use it to invalidate cached wrapper
//!   state (or simply compare against their own snapshot).
//!
//! Removal (`remove_child`) only detaches a node: the arena slot stays live,
//! so the handle remains valid (detached-node support). `free_node` /
//! arena slot reuse bump the slot generation, invalidating the old handle.

use crate::node::NodeId;
use crate::soa::DomStore;
use crate::Document;

/// Sentinel handle slot (no handle).
pub const WRAPPER_SLOT_NONE: u32 = u32::MAX;

/// A lazy JS wrapper handle: handle-table slot + generation. 8 bytes, Copy;
/// carries no pointer and retains no JS value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WrapperHandle {
    slot: u32,
    generation: u32,
}

impl WrapperHandle {
    pub const INVALID: Self = Self {
        slot: WRAPPER_SLOT_NONE,
        generation: 0,
    };

    #[inline]
    pub const fn new(slot: u32, generation: u32) -> Self {
        Self { slot, generation }
    }

    #[inline]
    pub const fn slot(self) -> u32 {
        self.slot
    }

    #[inline]
    pub const fn generation(self) -> u32 {
        self.generation
    }

    #[inline]
    pub const fn is_valid(self) -> bool {
        self.slot != WRAPPER_SLOT_NONE
    }

    /// Pack into a `u64` for passing across the JS bridge (`Number` safe up
    /// to 53 bits: slot < 2^21, generation < 2^32 — generation is also kept
    /// small by monotonic bump per release; both halves fit as separate
    /// fields in JSON if preferred).
    #[inline]
    pub const fn to_u64(self) -> u64 {
        ((self.generation as u64) << 32) | self.slot as u64
    }

    #[inline]
    pub const fn from_u64(raw: u64) -> Self {
        Self {
            slot: raw as u32,
            generation: (raw >> 32) as u32,
        }
    }
}

impl Default for WrapperHandle {
    fn default() -> Self {
        Self::INVALID
    }
}

#[derive(Debug, Clone, Copy)]
struct WrapperEntry {
    /// Arena node this handle wraps (only meaningful while `alive`).
    node: NodeId,
    /// Arena `slot_generation_array[node]` at handle creation; a mismatch
    /// means the slot was freed/reused.
    node_generation: u32,
    /// Monotonic generation of this handle-table slot; bumped on release.
    generation: u32,
    alive: bool,
    /// Global monotonic handle id (never reused) for diagnostics/tracing.
    monotonic_id: u64,
}

/// KYVELIX-W536A: minimum number of handle allocations between automatic
/// stale-entry sweeps (amortizes the O(entries) scan to O(1) per allocation).
const INITIAL_PRUNE_INTERVAL: usize = 64;

/// Per-document handle table. Stores only integers — never a JS reference.
///
/// KYVELIX-W443A: the table owns the authoritative `node -> handle slot`
/// index (`node_slots`) as well, so **only this table** needs interior
/// mutability (`Document::wrappers: Mutex<WrapperTable>`); the arena stays
/// immutable behind `&Document` and wrapper handle minting works from `&self`.
///
/// KYVELIX-W536A: the table self-prunes stale entries (arena node freed or
/// reused without an explicit `release`/`prune`) on allocation pressure, so
/// callers that never invoke `release_wrapper_handle`/`prune_wrapper_handles`
/// (e.g. the cdp native-DOM bridge) still cannot grow the table without
/// bound. Live and detached-node handles are never touched.
#[derive(Debug)]
pub struct WrapperTable {
    entries: Vec<WrapperEntry>,
    free_list: Vec<u32>,
    /// Node arena slot -> handle-table slot (`WRAPPER_SLOT_NONE` when none).
    /// Grown lazily to the highest wrapped `NodeId`; cleared by `clear()`.
    node_slots: Vec<u32>,
    live: u32,
    next_monotonic_id: u64,
    /// Handle allocations since the last stale-entry sweep.
    allocs_since_prune: usize,
    /// Allocation count at which the next automatic sweep runs (when the
    /// free list is empty and a new entry would otherwise be pushed).
    next_prune_interval: usize,
    /// Diagnostics: automatic sweeps performed / stale entries reclaimed.
    auto_prune_sweeps: u64,
    auto_prune_reclaimed: u64,
}

impl Default for WrapperTable {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            free_list: Vec::new(),
            node_slots: Vec::new(),
            live: 0,
            next_monotonic_id: 0,
            allocs_since_prune: 0,
            next_prune_interval: INITIAL_PRUNE_INTERVAL,
            auto_prune_sweeps: 0,
            auto_prune_reclaimed: 0,
        }
    }
}

impl WrapperTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// KYVELIX-W428A: reset the table to empty while retaining Vec capacity.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.free_list.clear();
        self.node_slots.clear();
        self.live = 0;
        self.next_monotonic_id = 0;
        self.allocs_since_prune = 0;
        self.next_prune_interval = INITIAL_PRUNE_INTERVAL;
        self.auto_prune_sweeps = 0;
        self.auto_prune_reclaimed = 0;
    }

    /// KYVELIX-W536A: automatic stale-entry sweeps performed so far.
    pub fn auto_prune_sweeps(&self) -> u64 {
        self.auto_prune_sweeps
    }

    /// KYVELIX-W536A: stale entries reclaimed by automatic sweeps so far.
    pub fn auto_prune_reclaimed(&self) -> u64 {
        self.auto_prune_reclaimed
    }

    /// KYVELIX-W536A: reclaim entries whose arena node was freed/reused.
    /// Caller holds the table lock. Never touches live or detached nodes.
    fn prune_stale(&mut self, arena: &DomStore) -> usize {
        let mut n = 0;
        for i in 0..self.entries.len() {
            let (alive, node, node_gen) = {
                let e = &self.entries[i];
                (e.alive, e.node, e.node_generation)
            };
            if !alive {
                continue;
            }
            let live = arena
                .slot_generation(node)
                .map(|g| g == node_gen)
                .unwrap_or(false);
            if !live && self.release_slot(i as u32) {
                n += 1;
            }
        }
        n
    }

    /// KYVELIX-W536A: schedule the next automatic sweep after a sweep that
    /// reclaimed `reclaimed` entries from a table of `len` entries. The
    /// interval is at least the number of reclaimed slots (so those slots are
    /// reused before scanning again) and at least half the table size (so the
    /// O(len) scan is amortized O(1) per allocation even when nothing is
    /// stale).
    fn schedule_next_prune(&mut self, reclaimed: usize) {
        let len = self.entries.len();
        self.allocs_since_prune = 0;
        self.next_prune_interval = reclaimed
            .max(len / 2)
            .max(INITIAL_PRUNE_INTERVAL);
    }

    #[inline]
    fn node_slot(&self, node: NodeId) -> u32 {
        self.node_slots
            .get(node.0 as usize)
            .copied()
            .unwrap_or(WRAPPER_SLOT_NONE)
    }

    #[inline]
    fn set_node_slot(&mut self, node: NodeId, slot: u32) {
        let idx = node.0 as usize;
        if idx >= self.node_slots.len() {
            if slot == WRAPPER_SLOT_NONE {
                return;
            }
            self.node_slots.resize(idx + 1, WRAPPER_SLOT_NONE);
        }
        self.node_slots[idx] = slot;
    }

    /// Handle-table slots allocated (live + free).
    pub fn capacity(&self) -> usize {
        self.entries.len()
    }

    pub fn live_count(&self) -> usize {
        self.live as usize
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// Number of handles ever created (monotonic counter).
    pub fn created_total(&self) -> u64 {
        self.next_monotonic_id
    }

    fn entry(&self, slot: u32) -> Option<&WrapperEntry> {
        self.entries.get(slot as usize)
    }

    fn allocate_slot(&mut self, node: NodeId, node_generation: u32) -> WrapperHandle {
        let id = self.next_monotonic_id;
        self.next_monotonic_id += 1;
        self.allocs_since_prune = self.allocs_since_prune.saturating_add(1);
        let handle = match self.free_list.pop() {
            Some(slot) => {
                let e = &mut self.entries[slot as usize];
                // `generation` was already bumped when the slot was released;
                // the new handle uses the new generation, so every old handle
                // for this slot stays invalid.
                e.node = node;
                e.node_generation = node_generation;
                e.alive = true;
                e.monotonic_id = id;
                WrapperHandle::new(slot, e.generation)
            }
            None => {
                let slot = self.entries.len() as u32;
                assert!(slot != WRAPPER_SLOT_NONE, "wrapper handle table exhausted");
                self.entries.push(WrapperEntry {
                    node,
                    node_generation,
                    generation: 1,
                    alive: true,
                    monotonic_id: id,
                });
                WrapperHandle::new(slot, 1)
            }
        };
        self.live += 1;
        self.set_node_slot(node, handle.slot());
        handle
    }

    fn release_slot(&mut self, slot: u32) -> bool {
        let Some(e) = self.entries.get_mut(slot as usize) else {
            return false;
        };
        if !e.alive {
            return false;
        }
        e.alive = false;
        let next = e.generation.wrapping_add(1);
        e.generation = if next == 0 { 1 } else { next };
        let node = e.node;
        self.live = self.live.saturating_sub(1);
        self.free_list.push(slot);
        if self.node_slot(node) == slot {
            self.set_node_slot(node, WRAPPER_SLOT_NONE);
        }
        true
    }
}

/// KYVELIX-W443A: lock the per-document handle table, recovering from a
/// poisoned mutex (every table mutation is a simple integer update that
/// leaves the table consistent, so recovery is safe).
#[inline]
fn lock_wrappers(doc: &Document) -> std::sync::MutexGuard<'_, WrapperTable> {
    doc.wrappers.lock().unwrap_or_else(|e| e.into_inner())
}

impl Document {
    /// Existing live wrapper handle for `node`, if any. O(1) through the
    /// table's `node -> slot` index; validates handle generation and the
    /// node's slot generation. Requires only `&self` (W443A).
    pub fn wrapper_handle(&self, node: NodeId) -> Option<WrapperHandle> {
        let node_gen = self.arena.slot_generation(node)?;
        let t = lock_wrappers(self);
        let slot = t.node_slot(node);
        if slot == WRAPPER_SLOT_NONE {
            return None;
        }
        let entry = t.entry(slot)?;
        if !entry.alive
            || entry.node != node
            || entry.node_generation != node_gen
            || entry.generation == 0
        {
            return None;
        }
        Some(WrapperHandle::new(slot, entry.generation))
    }

    /// Get or create the wrapper handle for a live node. Returns `None` for
    /// vacant/out-of-bounds nodes. Creation cost is O(1) and allocates only
    /// handle-table slots (no JS value, no per-node wrapper object in Rust).
    ///
    /// KYVELIX-W443A: works from `&self`; the wrapper table is interior
    /// mutable, so `Arc<Document>` readers can mint handles without `&mut`.
    pub fn ensure_wrapper_handle(&self, node: NodeId) -> Option<WrapperHandle> {
        let node_gen = self.arena.slot_generation(node)?;
        let mut t = lock_wrappers(self);
        let slot = t.node_slot(node);
        if slot != WRAPPER_SLOT_NONE {
            if let Some(e) = t.entry(slot) {
                if e.alive && e.node == node && e.node_generation == node_gen && e.generation != 0 {
                    return Some(WrapperHandle::new(slot, e.generation));
                }
            }
        }
        // KYVELIX-W536A: amortized stale-entry reclamation. Only when a new
        // slot would otherwise grow the table (free list empty) and enough
        // allocations have happened since the last sweep.
        if t.free_list.is_empty() && t.allocs_since_prune >= t.next_prune_interval {
            let reclaimed = t.prune_stale(&self.arena);
            t.auto_prune_sweeps = t.auto_prune_sweeps.saturating_add(1);
            t.auto_prune_reclaimed = t.auto_prune_reclaimed.saturating_add(reclaimed as u64);
            t.schedule_next_prune(reclaimed);
        }
        Some(t.allocate_slot(node, node_gen))
    }

    /// Resolve a handle back to its arena node. Returns `None` when the
    /// handle was released, its node slot was freed/reused, or the handle's
    /// generation no longer matches (stale after GC/release).
    pub fn resolve_wrapper_handle(&self, handle: WrapperHandle) -> Option<NodeId> {
        if !handle.is_valid() {
            return None;
        }
        let t = lock_wrappers(self);
        let entry = t.entry(handle.slot())?;
        if !entry.alive || entry.generation != handle.generation() {
            return None;
        }
        let node = entry.node;
        let node_gen = self.arena.slot_generation(node)?;
        if node_gen != entry.node_generation {
            return None;
        }
        if t.node_slot(node) != handle.slot() {
            return None;
        }
        Some(node)
    }

    /// Explicitly release a handle (e.g. from a JS FinalizationRegistry
    /// callback). Bumps the slot generation so the handle becomes invalid
    /// immediately; the slot can be reused with a fresh generation.
    pub fn release_wrapper_handle(&self, handle: WrapperHandle) -> bool {
        if !handle.is_valid() {
            return false;
        }
        let mut t = lock_wrappers(self);
        let (node, node_gen, handle_gen) = match t.entry(handle.slot()) {
            Some(e) => (e.node, e.node_generation, e.generation),
            None => return false,
        };
        if !t.entries[handle.slot() as usize].alive || handle_gen != handle.generation() {
            return false;
        }
        if self.arena.slot_generation(node) != Some(node_gen) {
            return false;
        }
        if t.node_slot(node) != handle.slot() {
            return false;
        }
        t.release_slot(handle.slot())
    }

    /// Reclaim handle-table entries whose arena node was freed/reused
    /// without releasing its handle. Returns the number reclaimed. Never
    /// touches the arena's live nodes.
    pub fn prune_wrapper_handles(&self) -> usize {
        let mut t = lock_wrappers(self);
        let n = t.prune_stale(&self.arena);
        t.schedule_next_prune(n);
        n
    }

    /// Number of live wrapper handles (diagnostics / memory accounting).
    pub fn wrapper_live_count(&self) -> usize {
        lock_wrappers(self).live_count()
    }

    /// Detach `id` from its parent (if any) and free its whole subtree from
    /// the arena, releasing any wrapper handles. Used by mutation paths that
    /// truly destroy nodes (DOM `removeChild` only detaches and keeps the
    /// node alive — use that when identity must survive).
    ///
    /// Returns the number of arena slots freed (0 if `id` was already gone).
    pub fn free_node(&mut self, id: NodeId) -> usize {
        if !self.arena.is_live(id) {
            return 0;
        }
        let pre = self.scan_cache_checkpoint();
        if let Some(parent) = self.parent(id) {
            let _ = self.remove_child(parent, id);
        }
        // Collect subtree iteratively (deep trees must not recurse).
        let mut stack = vec![id];
        let mut order: Vec<NodeId> = Vec::new();
        while let Some(cur) = stack.pop() {
            if !self.arena.is_live(cur) {
                continue;
            }
            order.push(cur);
            if let Some(children) = self.children(cur) {
                stack.extend(children.iter().copied());
            }
        }
        let mut freed = 0;
        for &node in order.iter().rev() {
            if let Some(parent) = self.parent(node) {
                let _ = self.remove_child(parent, node);
            }
            if let Some(handle) = self.wrapper_handle(node) {
                self.release_wrapper_handle(handle);
            }
            // KYVELIX-W503A: drop the element_by_id mapping for freed nodes
            // so getElementById never returns a dead slot.
            let id_attr = self
                .node(node)
                .and_then(|n| n.get_attr("id"))
                .map(|s| s.to_string());
            if let Some(idv) = id_attr {
                self.element_by_id.remove_if_node(&idv, node);
            }
            self.arena.free(node);
            freed += 1;
        }
        if freed > 0 {
            self.bump_mutation_epoch();
            self.scan_cache_note_full(pre);
        }
        freed
    }

    /// KYVELIX-W430A: existing live wrapper handles for `node`'s children,
    /// in document order, appended into a caller-owned buffer. Does **not**
    /// mint handles for unwrapped children (lazy-wrapper friendly); returns
    /// the number appended (does not clear `out`).
    pub fn children_existing_handles_into(
        &self,
        node: NodeId,
        out: &mut Vec<WrapperHandle>,
    ) -> usize {
        let mut n = 0usize;
        let mut cur = self.first_child(node);
        while let Some(child) = cur {
            if let Some(h) = self.wrapper_handle(child) {
                out.push(h);
                n += 1;
            }
            cur = self.next_sibling(child);
        }
        n
    }

    /// KYVELIX-W430A: children of `node` as wrapper handles, in document
    /// order, appended into a caller-owned `Vec` (capacity reused; no
    /// intermediate `Vec` is built inside the document). Handles are
    /// ensured idempotently (O(1) integer slot, **no JS reference**), so
    /// repeated calls on an unchanged tree push identical handles. Returns
    /// the number appended; `out` is not cleared.
    pub fn children_handles_into(
        &self,
        node: NodeId,
        out: &mut Vec<WrapperHandle>,
    ) -> usize {
        let mut n = 0usize;
        let mut cur = self.first_child(node);
        while let Some(child) = cur {
            if let Some(h) = self.ensure_wrapper_handle(child) {
                out.push(h);
                n += 1;
            }
            cur = self.next_sibling(child);
        }
        n
    }

    /// KYVELIX-W430A: handle for `node`'s parent (ensured on demand).
    pub fn parent_handle(&self, node: NodeId) -> Option<WrapperHandle> {
        let p = self.parent(node)?;
        self.ensure_wrapper_handle(p)
    }

    /// KYVELIX-W430A: handle for `node`'s first child (ensured on demand).
    pub fn first_child_handle(&self, node: NodeId) -> Option<WrapperHandle> {
        let c = self.first_child(node)?;
        self.ensure_wrapper_handle(c)
    }

    /// KYVELIX-W430A: handle for `node`'s last child (ensured on demand).
    pub fn last_child_handle(&self, node: NodeId) -> Option<WrapperHandle> {
        let c = self.last_child(node)?;
        self.ensure_wrapper_handle(c)
    }

    /// KYVELIX-W430A: handle for `node`'s next sibling (ensured on demand;
    /// generation-safe through W421A's handle+slot generation checks).
    pub fn next_sibling_handle(&self, node: NodeId) -> Option<WrapperHandle> {
        let s = self.next_sibling(node)?;
        self.ensure_wrapper_handle(s)
    }

    /// KYVELIX-W430A: handle for `node`'s previous sibling.
    pub fn prev_sibling_handle(&self, node: NodeId) -> Option<WrapperHandle> {
        let s = self.prev_sibling(node)?;
        self.ensure_wrapper_handle(s)
    }

    /// KYVELIX-W430A: iterator over `node`'s children (handles minted on
    /// demand, no intermediate Vec).
    pub fn children_handle_iter(&self, node: NodeId) -> ChildHandleIter<'_> {
        let first = self.first_child(node);
        ChildHandleIter {
            doc: self,
            next: first,
        }
    }

    /// KYVELIX-W430A: iterator over `node`'s following siblings.
    pub fn next_sibling_handle_iter(&self, node: NodeId) -> SiblingHandleIter<'_> {
        let first = self.next_sibling(node);
        SiblingHandleIter {
            doc: self,
            next: first,
            forward: true,
        }
    }

    /// KYVELIX-W430A: iterator over `node`'s preceding siblings (reverse
    /// document order).
    pub fn prev_sibling_handle_iter(&self, node: NodeId) -> SiblingHandleIter<'_> {
        let first = self.prev_sibling(node);
        SiblingHandleIter {
            doc: self,
            next: first,
            forward: false,
        }
    }

    /// KYVELIX-W430A: pre-order iterator over `root`'s subtree (inclusive,
    /// document order) yielding handles; depth-proportional state only, no
    /// result Vec.
    pub fn preorder_handle_iter(&self, root: NodeId) -> PreorderHandleIter<'_> {
        let live = self.arena.is_live(root);
        PreorderHandleIter {
            doc: self,
            root,
            current: if live { Some(root) } else { None },
        }
    }
}

/// KYVELIX-W430A: zero-Vec children handle iterator (`Document::children_handle_iter`).
pub struct ChildHandleIter<'a> {
    doc: &'a Document,
    next: Option<NodeId>,
}

impl<'a> Iterator for ChildHandleIter<'a> {
    type Item = WrapperHandle;

    fn next(&mut self) -> Option<WrapperHandle> {
        let id = self.next?;
        // Advance past the current child before minting its handle.
        self.next = self.doc.next_sibling(id);
        self.doc.ensure_wrapper_handle(id)
    }
}

/// KYVELIX-W430A: zero-Vec sibling handle iterator
/// (`Document::next_sibling_handle_iter` / `prev_sibling_handle_iter`).
pub struct SiblingHandleIter<'a> {
    doc: &'a Document,
    next: Option<NodeId>,
    forward: bool,
}

impl<'a> Iterator for SiblingHandleIter<'a> {
    type Item = WrapperHandle;

    fn next(&mut self) -> Option<WrapperHandle> {
        let id = self.next?;
        self.next = if self.forward {
            self.doc.next_sibling(id)
        } else {
            self.doc.prev_sibling(id)
        };
        self.doc.ensure_wrapper_handle(id)
    }
}

/// KYVELIX-W430A: zero-Vec pre-order traversal iterator
/// (`Document::preorder_handle_iter`).
pub struct PreorderHandleIter<'a> {
    doc: &'a Document,
    root: NodeId,
    current: Option<NodeId>,
}

impl<'a> Iterator for PreorderHandleIter<'a> {
    type Item = WrapperHandle;

    fn next(&mut self) -> Option<WrapperHandle> {
        let id = self.current?;
        // Compute the next node in document order before the mutable ensure.
        self.current = self.doc.next_preorder_within(id, self.root);
        self.doc.ensure_wrapper_handle(id)
    }
}

/// Keep `DomStore` in the signature docs: the handle table only ever touches
/// the arena's integer columns.
#[allow(dead_code)]
fn _arena_columns_referenced(store: &DomStore) -> (usize, usize) {
    (store.wrapper_slot_array.len(), store.wrapper_version_array.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_html;

    #[test]
    fn handle_is_eight_bytes_and_copy() {
        assert_eq!(std::mem::size_of::<WrapperHandle>(), 8);
        let h = WrapperHandle::new(7, 3);
        let h2 = h; // Copy
        assert_eq!(h, h2);
        assert_eq!(WrapperHandle::from_u64(h.to_u64()), h);
        assert_eq!(WrapperHandle::INVALID.to_u64(), (u32::MAX as u64));
        assert!(!WrapperHandle::INVALID.is_valid());
    }

    #[test]
    fn ensure_is_idempotent_per_node_and_generations_bump() {
        let doc = parse_html("<html><body><div id=a></div><p id=b></p></body></html>");
        let a = doc.get_element_by_id("a").unwrap();
        let b = doc.get_element_by_id("b").unwrap();
        let ha = doc.ensure_wrapper_handle(a).unwrap();
        assert_eq!(doc.ensure_wrapper_handle(a), Some(ha));
        let hb = doc.ensure_wrapper_handle(b).unwrap();
        assert_ne!(ha, hb);
        assert_eq!(doc.resolve_wrapper_handle(ha), Some(a));
        assert_eq!(doc.resolve_wrapper_handle(hb), Some(b));
        assert_eq!(doc.wrapper_live_count(), 2);
        assert!(doc.release_wrapper_handle(ha));
        assert!(!doc.release_wrapper_handle(ha));
        assert_eq!(doc.resolve_wrapper_handle(ha), None);
        // Reuse of the freed handle-table slot gets a fresh generation
        // (LIFO free list reuses the same slot index with bumped gen).
        let ha2 = doc.ensure_wrapper_handle(a).unwrap();
        assert_eq!(ha2.slot(), ha.slot());
        assert_ne!(ha2.generation(), ha.generation());
        assert_eq!(doc.resolve_wrapper_handle(ha), None);
        assert_eq!(doc.resolve_wrapper_handle(ha2), Some(a));
    }

    #[test]
    fn freed_node_invalidates_handle_and_reused_slot() {
        let mut doc = parse_html("<html><body><div id=a></div></body></html>");
        let a = doc.get_element_by_id("a").unwrap();
        let h = doc.ensure_wrapper_handle(a).unwrap();
        assert_eq!(doc.resolve_wrapper_handle(h), Some(a));
        // Detach only: identity/handle survive (detached-node support).
        let parent = doc.parent(a).unwrap();
        doc.remove_child(parent, a).unwrap();
        assert_eq!(doc.resolve_wrapper_handle(h), Some(a));
        assert_eq!(doc.arena.is_live(a), true);
        // Free the detached node -> generation bump -> handle stale.
        assert_eq!(doc.free_node(a), 1);
        assert!(!doc.arena.is_live(a));
        assert_eq!(doc.resolve_wrapper_handle(h), None);
        // Reuse the arena slot with a new element: old handle must not alias.
        let new = doc.create_element("span");
        assert_eq!(new, a);
        assert_eq!(doc.resolve_wrapper_handle(h), None);
        assert_eq!(doc.ensure_wrapper_handle(new).is_some(), true);
        // free_node released the handle already; prune has nothing to do.
        assert_eq!(doc.prune_wrapper_handles(), 0);
        assert_eq!(doc.wrapper_live_count(), 1);
    }

    #[test]
    fn prune_reclaims_handles_after_raw_arena_free() {
        let mut doc = parse_html("<html><body><div id=a></div></body></html>");
        let a = doc.get_element_by_id("a").unwrap();
        let h = doc.ensure_wrapper_handle(a).unwrap();
        // Simulate a direct arena free (bypassing Document::free_node).
        doc.arena.free(a);
        assert_eq!(doc.resolve_wrapper_handle(h), None);
        assert_eq!(doc.prune_wrapper_handles(), 1);
        assert_eq!(doc.wrapper_live_count(), 0);
        // Slot reused by a new node: old handle still invalid.
        let new = doc.create_element("div");
        assert_eq!(new, a);
        let h2 = doc.ensure_wrapper_handle(new).unwrap();
        assert_eq!(doc.resolve_wrapper_handle(h), None);
        assert_eq!(doc.resolve_wrapper_handle(h2), Some(new));
    }
}
