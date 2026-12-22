//! KYVELIX-W459A — epoch-invalidated DOM scan indexes and selector caches.
//!
//! All caches are keyed by `Document::mutation_epoch` (bumped by every
//! structural/attribute/text mutation routed through `Document`). The first
//! scan of a kind builds its index lazily; subsequent scans reuse it until
//! the epoch changes. Indexes store `NodeId`s in document (pre-order) order,
//! so snapshot collections and selector results preserve document order.
//!
//! `Document` is `Send + Sync`; the cache lives behind a `Mutex` and is only
//! held while reading/building indexes (never while invoking user visitors).

use crate::document::Selector;
use crate::node::NodeId;
use std::collections::HashMap;
use std::sync::Arc;

/// Candidate-narrowing hint extracted from a parsed selector (rightmost
/// compound). `All` means every element (universal selector); `None` (at the
/// call site) means no index applies and the caller falls back to a full walk.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Hint<'a> {
    All,
    Tag(&'a str),
    Class(&'a str),
    Id(&'a str),
}

/// Approximate memory footprint / hit counters for diagnostics and tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanCacheStats {
    pub epoch: u32,
    pub tag_index_built: bool,
    pub class_index_built: bool,
    pub name_index_built: bool,
    pub id_index_built: bool,
    pub tag_entries: usize,
    pub class_entries: usize,
    pub name_entries: usize,
    pub id_entries: usize,
    pub all_elements: usize,
    pub selector_cache_entries: usize,
    pub root_selector_cache_entries: usize,
    pub parsed_selector_cache_entries: usize,
    pub first_cache_entries: usize,
    pub text_cache_entries: usize,
    pub attr_scan_cache_entries: usize,
    pub approx_bytes: usize,
    pub builds: u64,
    pub hits: u64,
    pub misses: u64,
    pub invalidations: u64,
}

#[derive(Debug, Default)]
pub struct ScanCache {
    pub(crate) epoch: u32,
    /// KYVELIX-W460A: low-level mutation counters (DomStore structural/attr
    /// mutators + direct ElementData setters) that can move without a
    /// Document-level epoch bump. Any change invalidates all cached data.
    pub(crate) arena_seq: u64,
    pub(crate) element_seq: u64,
    /// KYVELIX-W471A: index keys are exact-size `Box<str>` (16 B fat pointer
    /// vs 24 B String) and value vectors are shrunk to fit after build.
    pub(crate) tag_index: Option<HashMap<Box<str>, Vec<NodeId>>>,
    pub(crate) class_index: Option<HashMap<Box<str>, Vec<NodeId>>>,
    pub(crate) name_index: Option<HashMap<Box<str>, Vec<NodeId>>>,
    pub(crate) id_index: Option<HashMap<Box<str>, Vec<NodeId>>>,
    pub(crate) all_elements: Vec<NodeId>,
    /// KYVELIX-W582A: document-order rank per arena slot (`u32::MAX` when not
    /// an indexed element). Maintained incrementally alongside `all_elements`
    /// so per-node index buckets stay in document order without an O(N)
    /// walk/rebuild per mutation.
    pub(crate) order_rank: Vec<u32>,
    pub(crate) order_valid: bool,
    /// Document-level `querySelectorAll` results keyed by selector string.
    /// KYVELIX-W503A: values are `Arc<[NodeId]>` so cache hits share the
    /// result list instead of cloning a Vec per call.
    pub(crate) selector_cache: HashMap<Box<str>, Arc<[NodeId]>>,
    /// Root-scoped selector results keyed by `(root, exclude_root)` then
    /// selector string (nested so lookups borrow `&str` with no allocation).
    pub(crate) root_selector_cache: HashMap<(NodeId, bool), HashMap<Box<str>, Arc<[NodeId]>>>,
    /// First-match cache for `querySelector` / `payload_query_selector`.
    pub(crate) first_cache: HashMap<(NodeId, bool), HashMap<Box<str>, Option<NodeId>>>,
    /// KYVELIX-W503A: parsed selector groups keyed by selector string.
    /// Parse-only data (independent of DOM state) so epoch invalidation keeps
    /// it; cleared only by `clear_all` (navigation / capacity overflow).
    pub(crate) parsed_selectors: HashMap<Box<str>, Arc<[Selector]>>,
    /// Cached text content keyed by `(node, visible_only)`; value is
    /// `(text, text_node_count)` (count used by `collect_text_into_cached`).
    pub(crate) text_cache: HashMap<(NodeId, bool), (String, usize)>,
    pub(crate) text_cache_bytes: usize,
    /// Cached bulk attribute scans keyed by `(root, attr_name)`; `Arc` so
    /// repeated callers share the result without cloning every value string.
    pub(crate) attr_scan_cache: HashMap<(NodeId, String), Arc<Vec<(NodeId, String)>>>,
    pub(crate) attr_scan_cache_bytes: usize,
    pub(crate) builds: u64,
    pub(crate) hits: u64,
    pub(crate) misses: u64,
    pub(crate) invalidations: u64,
}

pub(crate) const SELECTOR_CACHE_CAP: usize = 256;
pub(crate) const PARSED_SELECTOR_CACHE_CAP: usize = 256;
pub(crate) const ROOT_SELECTOR_CACHE_CAP: usize = 256;
pub(crate) const FIRST_CACHE_CAP: usize = 256;
pub(crate) const TEXT_CACHE_CAP: usize = 8;
pub(crate) const TEXT_CACHE_MAX_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const ATTR_SCAN_CACHE_CAP: usize = 16;
pub(crate) const ATTR_SCAN_CACHE_MAX_BYTES: usize = 2 * 1024 * 1024;

impl ScanCache {
    /// Drop all cached data when the document epoch moved on. O(1) when the
    /// epoch matches (the common case).
    pub(crate) fn ensure_epoch(&mut self, epoch: u32, arena_seq: u64, element_seq: u64) {
        if self.epoch != epoch || self.arena_seq != arena_seq || self.element_seq != element_seq {
            self.clear_data();
            self.epoch = epoch;
            self.arena_seq = arena_seq;
            self.element_seq = element_seq;
            self.invalidations += 1;
        }
    }

    pub(crate) fn clear_data(&mut self) {
        self.tag_index = None;
        self.class_index = None;
        self.name_index = None;
        self.id_index = None;
        self.all_elements.clear();
        self.order_rank.clear();
        self.order_valid = false;
        self.selector_cache.clear();
        self.root_selector_cache.clear();
        self.first_cache.clear();
        self.text_cache.clear();
        self.text_cache_bytes = 0;
        self.attr_scan_cache.clear();
        self.attr_scan_cache_bytes = 0;
    }

    /// KYVELIX-W582A: invalidate only cached selector result lists (parsed
    /// selectors and index maps survive).
    pub(crate) fn invalidate_results(&mut self) {
        self.selector_cache.clear();
        self.root_selector_cache.clear();
        self.first_cache.clear();
    }

    /// Invalidate only cached text content (indexes / attr scans survive).
    pub(crate) fn invalidate_text(&mut self) {
        self.text_cache.clear();
        self.text_cache_bytes = 0;
    }

    /// Invalidate cached inline-visible text entries only (key.1 == true),
    /// keeping plain `textContent` entries.
    pub(crate) fn invalidate_visible_text(&mut self) {
        self.text_cache.retain(|(_, visible), _| !*visible);
        let mut bytes = 0usize;
        for (v, _) in self.text_cache.values() {
            bytes += v.capacity();
        }
        self.text_cache_bytes = bytes;
    }

    /// Invalidate all cached bulk attribute scans (structural changes).
    pub(crate) fn invalidate_attr_scan_all(&mut self) {
        self.attr_scan_cache.clear();
        self.attr_scan_cache_bytes = 0;
    }

    /// Invalidate cached bulk attribute scans only for `name`.
    pub(crate) fn invalidate_attr_scan_name(&mut self, name: &str) {
        self.attr_scan_cache.retain(|(_, n), _| n != name);
        let mut bytes = 0usize;
        for ((_, k), v) in self.attr_scan_cache.iter() {
            bytes += k.capacity();
            bytes += v.capacity() * std::mem::size_of::<(NodeId, String)>();
            for (_, s) in v.iter() {
                bytes += s.capacity();
            }
        }
        self.attr_scan_cache_bytes = bytes;
    }

    /// Install document order (`all_elements` + per-slot ranks).
    pub(crate) fn apply_order(&mut self, all: Vec<NodeId>, rank: Vec<u32>) {
        self.all_elements = all;
        self.order_rank = rank;
        self.order_valid = true;
    }

    #[inline]
    pub(crate) fn rank_of(&self, id: NodeId) -> Option<usize> {
        let r = *self.order_rank.get(id.0 as usize)?;
        if r == u32::MAX {
            None
        } else {
            Some(r as usize)
        }
    }

    /// Full reset (used by `Document::clear_retain_capacity`).
    pub(crate) fn clear_all(&mut self) {
        self.clear_data();
        self.parsed_selectors.clear();
        self.epoch = 0;
        self.arena_seq = 0;
        self.element_seq = 0;
        self.builds = 0;
        self.hits = 0;
        self.misses = 0;
        self.invalidations = 0;
    }

    fn map_bytes(map: &HashMap<Box<str>, Vec<NodeId>>) -> usize {
        let mut bytes = map.capacity()
            * (std::mem::size_of::<(Box<str>, Vec<NodeId>)>() + 1);
        for (k, v) in map.iter() {
            bytes += k.len() + v.capacity() * std::mem::size_of::<NodeId>();
        }
        bytes
    }

    pub(crate) fn approx_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>();
        if let Some(m) = &self.tag_index {
            bytes += Self::map_bytes(m);
        }
        if let Some(m) = &self.class_index {
            bytes += Self::map_bytes(m);
        }
        if let Some(m) = &self.name_index {
            bytes += Self::map_bytes(m);
        }
        if let Some(m) = &self.id_index {
            bytes += Self::map_bytes(m);
        }
        bytes += self.all_elements.capacity() * std::mem::size_of::<NodeId>();
        bytes += self.order_rank.capacity() * std::mem::size_of::<u32>();
        bytes += self.selector_cache.capacity()
            * (std::mem::size_of::<(Box<str>, Arc<[NodeId]>)>() + 1);
        for (k, v) in self.selector_cache.iter() {
            bytes += k.len() + v.len() * std::mem::size_of::<NodeId>();
        }
        bytes += self.root_selector_cache.capacity()
            * (std::mem::size_of::<((NodeId, bool), HashMap<Box<str>, Arc<[NodeId]>>)>() + 1);
        for (_, m) in self.root_selector_cache.iter() {
            bytes += m.capacity() * (std::mem::size_of::<(Box<str>, Arc<[NodeId]>)>() + 1);
            for (k, v) in m.iter() {
                bytes += k.len() + v.len() * std::mem::size_of::<NodeId>();
            }
        }
        bytes += self.first_cache.capacity()
            * (std::mem::size_of::<((NodeId, bool), HashMap<Box<str>, Option<NodeId>>)>() + 1);
        for (_, m) in self.first_cache.iter() {
            bytes += m.capacity() * (std::mem::size_of::<(Box<str>, Option<NodeId>)>() + 1);
            for (k, _) in m.iter() {
                bytes += k.len();
            }
        }
        bytes += self.parsed_selectors.capacity()
            * (std::mem::size_of::<(Box<str>, Arc<[Selector]>)>() + 1);
        for (k, _) in self.parsed_selectors.iter() {
            bytes += k.len();
        }
        bytes += self.text_cache.capacity()
            * (std::mem::size_of::<((NodeId, bool), (String, usize))>() + 1);
        for (_, (v, _)) in self.text_cache.iter() {
            bytes += v.capacity();
        }
        bytes += self.attr_scan_cache.capacity()
            * (std::mem::size_of::<((NodeId, String), Arc<Vec<(NodeId, String)>>)>() + 1);
        for ((_, k), v) in self.attr_scan_cache.iter() {
            bytes += k.capacity();
            bytes += v.capacity() * std::mem::size_of::<(NodeId, String)>();
            for (_, s) in v.iter() {
                bytes += s.capacity();
            }
        }
        bytes
    }

    pub(crate) fn stats(&self) -> ScanCacheStats {
        // KYVELIX-W582A: `all_elements`/`order_rank` are shared by every
        // index and maintained incrementally; `tag_index_built` still tracks
        // whether the tag map itself exists.
        let count = |m: &Option<HashMap<Box<str>, Vec<NodeId>>>| -> (bool, usize) {
            match m {
                Some(m) => (true, m.values().map(|v| v.len()).sum()),
                None => (false, 0),
            }
        };
        let (tag_built, tag_entries) = count(&self.tag_index);
        let (class_built, class_entries) = count(&self.class_index);
        let (name_built, name_entries) = count(&self.name_index);
        let (id_built, id_entries) = count(&self.id_index);
        ScanCacheStats {
            epoch: self.epoch,
            tag_index_built: tag_built,
            class_index_built: class_built,
            name_index_built: name_built,
            id_index_built: id_built,
            tag_entries,
            class_entries,
            name_entries,
            id_entries,
            all_elements: self.all_elements.len(),
            selector_cache_entries: self.selector_cache.len(),
            root_selector_cache_entries: self.root_selector_cache.values().map(|m| m.len()).sum(),
            parsed_selector_cache_entries: self.parsed_selectors.len(),
            first_cache_entries: self.first_cache.values().map(|m| m.len()).sum(),
            text_cache_entries: self.text_cache.len(),
            attr_scan_cache_entries: self.attr_scan_cache.len(),
            approx_bytes: self.approx_bytes(),
            builds: self.builds,
            hits: self.hits,
            misses: self.misses,
            invalidations: self.invalidations,
        }
    }
}

/// KYVELIX-W582A: insert `id` into a document-order-sorted index bucket
/// using the shared rank column (binary search + memmove; no O(N) rebuild).
pub(crate) fn index_insert(
    map: &mut HashMap<Box<str>, Vec<NodeId>>,
    key: &str,
    id: NodeId,
    ranks: &[u32],
) {
    let r = ranks.get(id.0 as usize).copied().unwrap_or(u32::MAX);
    if let Some(v) = map.get_mut(key) {
        let mut lo = 0usize;
        let mut hi = v.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            let mr = ranks.get(v[mid].0 as usize).copied().unwrap_or(u32::MAX);
            if mr < r {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if v.get(lo) == Some(&id) {
            return;
        }
        // Skip any same-rank duplicates (same id) already present.
        let mut pos = lo;
        while pos < v.len()
            && ranks.get(v[pos].0 as usize).copied().unwrap_or(u32::MAX) == r
        {
            if v[pos] == id {
                return;
            }
            pos += 1;
        }
        v.insert(pos, id);
    } else {
        map.insert(key.into(), vec![id]);
    }
}

/// Remove `id` from a sorted index bucket; drops the bucket when empty so
/// dynamic class/name/id churn cannot grow the maps without bound.
pub(crate) fn index_remove(
    map: &mut HashMap<Box<str>, Vec<NodeId>>,
    key: &str,
    id: NodeId,
    ranks: &[u32],
) {
    let r = ranks.get(id.0 as usize).copied().unwrap_or(u32::MAX);
    let mut empty = false;
    if let Some(v) = map.get_mut(key) {
        let mut lo = 0usize;
        let mut hi = v.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            let mr = ranks.get(v[mid].0 as usize).copied().unwrap_or(u32::MAX);
            if mr < r {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let mut i = lo;
        while i < v.len()
            && ranks.get(v[i].0 as usize).copied().unwrap_or(u32::MAX) == r
        {
            if v[i] == id {
                v.remove(i);
            } else {
                i += 1;
            }
        }
        empty = v.is_empty();
    }
    if empty {
        map.remove(key);
    }
}
