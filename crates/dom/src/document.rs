use crate::arena::{ElementData, NodeData};
use crate::events::{Event, EventDispatcher};
use crate::mutation::{queue_mutation, MutationObserverList, MutationRecord, MutationType};
use crate::node::{Node, NodeFlags, NodeId};
use crate::observers::{IntersectionObserver, ResizeObserver};
use crate::ranges::Range;
use crate::scan_cache::{
    index_insert, index_remove, Hint, ScanCache, ScanCacheStats, ATTR_SCAN_CACHE_CAP,
    ATTR_SCAN_CACHE_MAX_BYTES, FIRST_CACHE_CAP, PARSED_SELECTOR_CACHE_CAP,
    ROOT_SELECTOR_CACHE_CAP, SELECTOR_CACHE_CAP, TEXT_CACHE_CAP, TEXT_CACHE_MAX_BYTES,
};
use crate::selection::Selection;
use crate::shadow::{ShadowRoot, ShadowMode};
use crate::soa::DomStore;
use indexmap::IndexMap;
use smallvec::SmallVec;
use std::sync::Arc;
use url::Url;

/// KYVELIX-W435A: compact id -> node index. Id strings live in one shared
/// byte arena (growth reallocs only) instead of one String allocation per id
/// attribute; open-addressing buckets store entry indices. Semantics match
/// the previous IndexMap: last insert wins, get/remove by &str.
#[derive(Debug, Default)]
pub struct ElementIdIndex {
    entries: Vec<IdEntry>,
    bytes: Vec<u8>,
    /// entry index + 1 (0 = empty slot); length is a power of two.
    buckets: Vec<u32>,
}

#[derive(Debug, Clone, Copy)]
struct IdEntry {
    offset: u32,
    len: u32,
    hash: u32,
    node: NodeId,
}

impl ElementIdIndex {
    #[inline]
    fn hash_bytes(b: &[u8]) -> u32 {
        let mut h = 2_166_136_261u32;
        for &c in b {
            h ^= c as u32;
            h = h.wrapping_mul(16_777_619);
        }
        h
    }
    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes.clear();
        for b in self.buckets.iter_mut() {
            *b = 0;
        }
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn reserve(&mut self, n: usize) {
        self.entries.reserve(n);
        self.bytes.reserve(n.saturating_mul(8));
        let need = ((n.saturating_mul(10) / 7) + 8).next_power_of_two().max(64);
        if self.buckets.len() < need {
            self.buckets = vec![0u32; need];
            self.rehash();
        }
    }
    fn rehash(&mut self) {
        for b in self.buckets.iter_mut() {
            *b = 0;
        }
        let mask = (self.buckets.len() - 1) as u32;
        for (i, e) in self.entries.iter().enumerate() {
            let mut slot = (e.hash & mask) as usize;
            while self.buckets[slot] != 0 {
                slot = (slot + 1) & (mask as usize);
            }
            self.buckets[slot] = (i as u32) + 1;
        }
    }
    fn find(&self, id: &str) -> Option<(usize, usize)> {
        if self.buckets.is_empty() {
            return None;
        }
        let key = id.as_bytes();
        let hash = Self::hash_bytes(key);
        let mask = self.buckets.len() - 1;
        let mut slot = (hash as usize) & mask;
        loop {
            let v = self.buckets[slot];
            if v == 0 {
                return None;
            }
            let idx = (v - 1) as usize;
            let e = self.entries[idx];
            if e.hash == hash && e.len as usize == key.len() {
                let off = e.offset as usize;
                if &self.bytes[off..off + key.len()] == key {
                    return Some((slot, idx));
                }
            }
            slot = (slot + 1) & mask;
        }
    }
    pub fn insert_str(&mut self, id: &str, node: NodeId) {
        if let Some((_, idx)) = self.find(id) {
            self.entries[idx].node = node;
            return;
        }
        let key = id.as_bytes();
        if (self.entries.len() + 1) * 10 >= self.buckets.len() * 7 {
            let mut new_len = if self.buckets.is_empty() { 64 } else { self.buckets.len() * 2 };
            while (self.entries.len() + 1) * 10 >= new_len * 7 {
                new_len *= 2;
            }
            self.buckets = vec![0u32; new_len];
            self.rehash();
        }
        let off = self.bytes.len();
        self.bytes.extend_from_slice(key);
        let hash = Self::hash_bytes(key);
        self.entries.push(IdEntry {
            offset: off as u32,
            len: key.len() as u32,
            hash,
            node,
        });
        let idx = self.entries.len();
        let mask = self.buckets.len() - 1;
        let mut slot = (hash as usize) & mask;
        while self.buckets[slot] != 0 {
            slot = (slot + 1) & mask;
        }
        self.buckets[slot] = idx as u32;
    }
    pub fn get(&self, id: &str) -> Option<&NodeId> {
        self.find(id).map(|(_, idx)| &self.entries[idx].node)
    }
    pub fn shift_remove(&mut self, id: &str) {
        if let Some((_, idx)) = self.find(id) {
            self.entries.swap_remove(idx);
            self.rehash();
            if self.entries.is_empty() {
                // keep buckets allocated; they are already zeroed by rehash
            }
        }
    }
    /// KYVELIX-W503A: remove `id` only when it currently maps to `node`
    /// (dynamic id changes / node destruction must not evict another
    /// element's mapping for a duplicate id).
    pub fn remove_if_node(&mut self, id: &str, node: NodeId) {
        if let Some((_, idx)) = self.find(id) {
            if self.entries[idx].node == node {
                self.entries.swap_remove(idx);
                self.rehash();
            }
        }
    }
}

/// SoA-backed document. `arena` is the archetype-based column store
/// (soa.rs): hot structural columns + dense per-archetype payload arrays,
/// all keyed by `NodeId = u32` (arena identity unchanged from the pre-SoA
/// layout, so layout/css/cdp consumers keep compiling).
#[derive(Debug, Default)]
pub struct Document {
    pub arena: DomStore,
    /// KYVELIX-W79A: top-level children of the document (doctype, comments,
    /// and the html element) in insertion order. The arena has no Document
    /// node slot, so the parser records document-level nodes here; the html
    /// element is additionally discoverable via `document_element()`.
    pub document_children: Vec<NodeId>,
    /// KYVELIX-W79A: template element -> its `content` DocumentFragment
    /// (populated by the HTML parser; see html.rs `start_template`).
    pub template_contents: IndexMap<NodeId, NodeId>,
    pub quirks_mode: bool,
    pub url: Option<Url>,
    /// KYVELIX-W421A: document base URL for link resolution (falls back to
    /// `url` when unset). Set explicitly by the loader/bridge.
    pub base_url: Option<Url>,
    pub title: String,
    pub element_by_id: ElementIdIndex,
    pub event_dispatcher: EventDispatcher,
    pub mutation_observers: MutationObserverList,
    /// KYVELIX-W503A: target -> observer indices for the legacy observer
    /// list (rebuilt lazily when `mutation_observers.len()` changes or a
    /// lookup detects a retargeted observer).
    pub(crate) observer_index: std::collections::HashMap<NodeId, Vec<usize>>,
    pub(crate) observer_index_len: usize,
    pub(crate) observer_index_targets: Vec<NodeId>,
    pub intersection_observers: Vec<IntersectionObserver>,
    pub resize_observers: Vec<ResizeObserver>,
    pub selection: Selection,
    pub compat_mode: CompatMode,
    /// KYVELIX-W393A: cached `document_element()` slot. Populated the first
    /// time an `html` element is created (lowest slot wins, matching the old
    /// slot-order scan). Avoids an O(arena) scan on every `document_element`,
    /// `head`, `body`, and `querySelector*` call.
    pub document_element_hint: Option<NodeId>,
    /// KYVELIX-W421A: generation-checked lazy wrapper handle table. Stores
    /// only integers (no JS references); see wrapper.rs.
    /// KYVELIX-W443A: interior-mutable (`Mutex`) so wrapper handle minting,
    /// resolution, release and pruning work from `&Document` (`Arc<Document>`
    /// readers / `jsrt::dom_wrapper::DomWrapperBridge::&self` methods) without
    /// changing any read-only arena accessor. `Document` stays `Send + Sync`.
    pub wrappers: std::sync::Mutex<crate::wrapper::WrapperTable>,
    /// KYVELIX-W430A: document-wide mutation epoch, bumped on every
    /// structural/attribute mutation routed through `Document` (and on
    /// `free_node`). Carried in compact bridge payload headers so JS wrappers
    /// can invalidate any document-level cached state in O(1); per-node
    /// invalidation still uses the `wrapper_version_array` column.
    pub mutation_epoch: u32,
    /// KYVELIX-W445A: interior-mutable mutation journal. Page-script mutations
    /// are recorded against generation-checked wrapper handles from `&Document`
    /// and replayed deterministically with `&mut Document` at sync points
    /// (`Document::journal_drain_apply`). See journal.rs.
    pub journal: crate::journal::MutationJournal,
    /// KYVELIX-W459A: epoch-invalidated scan indexes (tag/class/name/id),
    /// selector-result caches, text cache and bulk attribute-scan cache.
    /// Interior-mutable so read-only `&Document` queries can populate/reuse
    /// them; invalidated lazily when `mutation_epoch` changes.
    pub scan_cache: std::sync::Mutex<ScanCache>,
    /// KYVELIX-W466A: script-facing event listener registry (interior
    /// mutable; per-document isolation; cleared on navigation/teardown).
    pub script_events: std::sync::Mutex<crate::script_dom::ScriptEventRegistry>,
    /// KYVELIX-W466A: script-facing MutationObserver registry.
    pub script_observers: std::sync::Mutex<crate::script_dom::ScriptObserverRegistry>,
    /// Fast non-locking check for script observers (0 = none).
    pub script_observer_count: std::sync::atomic::AtomicUsize,
    /// KYVELIX-W466A: script-facing custom element registry (stub).
    pub script_custom_elements: std::sync::Mutex<crate::custom_elements::CustomElementRegistry>,
    /// KYVELIX-W466A: document.readyState (0 loading, 1 interactive, 2 complete).
    pub script_ready_state: std::sync::atomic::AtomicU8,
    /// KYVELIX-W466A: basic per-document cookie jar (name, value).
    pub script_cookies: std::sync::Mutex<Vec<(String, String)>>,
    /// KYVELIX-W466A: pending document.title override (applied at drain).
    pub script_title: std::sync::Mutex<Option<String>>,
    /// KYVELIX-W543A: lock-free "title override pending" hint for hot
    /// `needs_drain` checks. Updated while holding the `script_title` lock.
    pub script_title_pending: std::sync::atomic::AtomicBool,
    /// KYVELIX-W471A: bounded per-document string interner for long tag/attr
    /// names, namespaces and repeated attribute values (Arc<str> shared by
    /// DOM payloads; cleared with the document).
    pub(crate) interner: crate::name_str::StrInterner,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompatMode {
    Quirks,
    LimitedQuirks,
    NoQuirks,
}

impl Default for CompatMode {
    fn default() -> Self {
        CompatMode::NoQuirks
    }
}

/// KYVELIX-W428A: cheap RFC-3986 scheme prefix check (`alpha *(alnum/+/-/.) ":"`).
/// Lets relative hrefs skip `Url::parse` when there is no base URL (identical
/// result: `Url::parse` rejects scheme-less input with RelativeUrlWithoutBase).
fn has_url_scheme(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() || !b[0].is_ascii_alphabetic() {
        return false;
    }
    for &c in &b[1..] {
        if c == b':' {
            return true;
        }
        if !(c.is_ascii_alphanumeric() || c == b'+' || c == b'-' || c == b'.') {
            return false;
        }
    }
    false
}

/// KYVELIX-W421A: document-level metadata snapshot (base URL + core flags).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DocumentMetadata {
    pub url: Option<String>,
    pub base_url: Option<String>,
    pub title: String,
    pub quirks_mode: bool,
    pub compat_mode: CompatMode,
    pub slots: usize,
    pub live_nodes: usize,
}

impl Document {
    pub fn new() -> Self {
        Self::default()
    }

    /// KYVELIX-W422A: pre-reserve arena/SoA column capacity for a full
    /// document parse from the input-derived size estimate.
    pub(crate) fn reserve_parse_capacity(
        &mut self,
        slots: usize,
        elements: usize,
        texts: usize,
        comments: usize,
    ) {
        self.arena
            .reserve_parse(slots, elements, texts, comments, 2, 1, 1);
        self.document_children.reserve(8);
        self.element_by_id.reserve(elements / 8 + 4);
    }

    /// KYVELIX-W428A: reset the document to an empty tree while retaining
    /// arena/column/map capacities (used by `parse_html_into` for streaming
    /// partial/finish reparses without re-growing the SoA columns).
    pub fn clear_retain_capacity(&mut self) {
        self.arena.clear_retain_capacity();
        self.document_children.clear();
        self.template_contents.clear();
        self.quirks_mode = false;
        self.url = None;
        self.base_url = None;
        self.title.clear();
        self.element_by_id.clear();
        self.event_dispatcher.clear();
        self.mutation_observers.entries_mut().clear();
        self.mutation_observers.clear_dirty();
        self.observer_index.clear();
        self.observer_index_len = 0;
        self.observer_index_targets.clear();
        self.intersection_observers.clear();
        self.resize_observers.clear();
        self.selection = Selection::default();
        self.compat_mode = CompatMode::NoQuirks;
        self.document_element_hint = None;
        self.wrappers
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.mutation_epoch = 0;
        self.journal.reset();
        self.scan_cache
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .clear_all();
        self.interner.clear();
        self.clear_script_state();
    }

    /// KYVELIX-W466A: clear all script-facing state (listeners, observers,
    /// custom element definitions/queue, cookies, title override, readyState).
    /// Called by `clear_retain_capacity` and by `ScriptDom::teardown` on
    /// navigation. Interior-mutable so `&Document` teardown works.
    pub fn clear_script_state(&self) {
        self.script_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.script_observers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.script_observer_count
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.script_custom_elements
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.script_ready_state
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.script_cookies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        {
            let mut title = self
                .script_title
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *title = None;
            self.script_title_pending
                .store(false, std::sync::atomic::Ordering::Release);
        }
    }

    /// KYVELIX-W466A: clear only script event listeners (navigation teardown).
    pub fn clear_script_listeners(&self) {
        self.script_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// KYVELIX-W466A: true when either the legacy Rust observer list or the
    /// script-facing observer registry has entries.
    pub(crate) fn has_mutation_observers(&self) -> bool {
        !self.mutation_observers.is_empty()
            || self
                .script_observer_count
                .load(std::sync::atomic::Ordering::Relaxed)
                > 0
    }

    /// KYVELIX-W421A: effective base URL (`base_url`, else `url`).
    pub fn base_url(&self) -> Option<&Url> {
        self.base_url.as_ref().or(self.url.as_ref())
    }

    pub fn set_base_url(&mut self, url: Url) {
        self.base_url = Some(url);
    }

    /// Parse/set the base URL; a relative value is joined against `url` when
    /// present. Returns `true` when a URL was stored.
    pub fn set_base_url_str(&mut self, raw: &str) -> bool {
        let parsed = Url::parse(raw).ok().or_else(|| {
            self.url.as_ref().and_then(|u| u.join(raw).ok())
        });
        match parsed {
            Some(u) => {
                self.base_url = Some(u);
                true
            }
            None => false,
        }
    }

    /// Resolve `href` against the document base URL (`base_url` / `url`).
    /// Absolute URLs parse directly; returns `None` for unparseable values.
    pub fn resolve_url(&self, href: &str) -> Option<String> {
        let mut out = String::new();
        if self.resolve_url_into(href, &mut out) {
            Some(out)
        } else {
            None
        }
    }

    /// KYVELIX-W428A: resolve `href` borrowing the input when the parsed URL
    /// serializes identically (canonical absolute hrefs), else owning the
    /// serialized URL. Same output as [`Document::resolve_url`].
    pub fn resolve_url_cow<'a>(&'a self, href: &'a str) -> Option<std::borrow::Cow<'a, str>> {
        let base = self.base_url();
        if base.is_none() && !has_url_scheme(href) {
            return None;
        }
        if let Ok(u) = Url::parse(href) {
            if u.as_str() == href {
                return Some(std::borrow::Cow::Borrowed(href));
            }
            return Some(std::borrow::Cow::Owned(u.as_str().to_string()));
        }
        if let Some(b) = base {
            if let Ok(u) = b.join(href) {
                return Some(std::borrow::Cow::Owned(u.as_str().to_string()));
            }
        }
        None
    }

    /// KYVELIX-W428A: resolve `href` into a caller-owned buffer (cleared on
    /// success, reused capacity; no `to_string` allocation). Returns `true`
    /// when a URL was produced.
    pub fn resolve_url_into(&self, href: &str, out: &mut String) -> bool {
        let base = self.base_url();
        if base.is_none() && !has_url_scheme(href) {
            return false;
        }
        if let Ok(u) = Url::parse(href) {
            out.clear();
            out.push_str(u.as_str());
            return true;
        }
        if let Some(b) = base {
            if let Ok(u) = b.join(href) {
                out.clear();
                out.push_str(u.as_str());
                return true;
            }
        }
        false
    }

    /// Document metadata snapshot (base URL, title, quirks/compat, counts).
    pub fn metadata(&self) -> DocumentMetadata {
        let mut out = DocumentMetadata::default();
        self.metadata_into(&mut out);
        out
    }

    /// KYVELIX-W428A: fill `out` reusing its String capacities (no per-call
    /// allocation once warm; `None` fields drop their old String).
    pub fn metadata_into(&self, out: &mut DocumentMetadata) {
        match self.url.as_ref() {
            Some(u) => {
                let s = out.url.get_or_insert_with(String::new);
                s.clear();
                s.push_str(u.as_str());
            }
            None => out.url = None,
        }
        match self.base_url() {
            Some(u) => {
                let s = out.base_url.get_or_insert_with(String::new);
                s.clear();
                s.push_str(u.as_str());
            }
            None => out.base_url = None,
        }
        out.title.clear();
        out.title.push_str(&self.title);
        out.quirks_mode = self.quirks_mode;
        out.compat_mode = self.compat_mode;
        out.slots = self.arena.len();
        out.live_nodes = self.arena.live_count();
    }

    /// KYVELIX-W421A: set an attribute through the document so the node's
    /// wrapper version column is bumped (lazy wrappers invalidate cached
    /// attribute state). Returns `false` for a vacant/ghost node.
    pub fn set_attribute(&mut self, id: NodeId, name: &str, value: &str) -> bool {
        if !self.arena.is_live(id) {
            return false;
        }
        let pre = self.scan_cache_checkpoint();
        let is_id = name == "id";
        let cache_old = if is_id || name == "class" || name == "name" || name == "style" || name == "hidden" {
            self.node(id).and_then(|n| n.get_attr(name)).map(|s| s.to_string())
        } else {
            None
        };
        let old_id = if is_id { cache_old.clone() } else { None };
        let record_observers = self.has_mutation_observers();
        let old_value = if record_observers {
            self.node(id).and_then(|n| n.get_attr(name)).map(Arc::<str>::from)
        } else {
            None
        };
        if let Some(node) = self.arena.node_mut(id) {
            node.set_attr_no_global(name, value);
        }
        if is_id && self.arena.node_type(id) == Some(crate::soa::NodeType::Element) {
            if let Some(old) = old_id.as_deref() {
                if old != value {
                    self.element_by_id.remove_if_node(old, id);
                }
            }
            if !value.is_empty() {
                self.element_by_id.insert_str(value, id);
            }
        }
        self.arena.bump_wrapper_version(id);
        // KYVELIX-W445A: attribute writes are style-affecting (inline style,
        // class/id/attr selectors, hidden) -> invalidate style_version too.
        self.arena.bump_style_version(id);
        self.bump_mutation_epoch();
        self.scan_cache_note_attr(pre, id, name, cache_old.as_deref(), Some(value));
        if record_observers {
            queue_mutation(
                self,
                MutationRecord {
                    mutation_type: MutationType::Attributes,
                    target: id,
                    added_nodes: SmallVec::new(),
                    removed_nodes: SmallVec::new(),
                    previous_sibling: None,
                    next_sibling: None,
                    attribute_name: Some(Arc::from(name)),
                    attribute_namespace: None,
                    old_value,
                },
            );
        }
        true
    }

    /// KYVELIX-W421A: remove an attribute and bump the wrapper version.
    pub fn remove_attribute(&mut self, id: NodeId, name: &str) -> bool {
        if !self.arena.is_live(id) {
            return false;
        }
        let pre = self.scan_cache_checkpoint();
        let is_id = name == "id";
        let cache_old = if is_id || name == "class" || name == "name" || name == "style" || name == "hidden" {
            self.node(id).and_then(|n| n.get_attr(name)).map(|s| s.to_string())
        } else {
            None
        };
        let old_id = if is_id { cache_old.clone() } else { None };
        let record_observers = self.has_mutation_observers();
        let old_value = if record_observers {
            self.node(id).and_then(|n| n.get_attr(name)).map(Arc::<str>::from)
        } else {
            None
        };
        if let Some(node) = self.arena.node_mut(id) {
            node.remove_attr_no_global(name);
        }
        if is_id {
            if let Some(old) = old_id.as_deref() {
                self.element_by_id.remove_if_node(old, id);
            }
        }
        self.arena.bump_wrapper_version(id);
        self.arena.bump_style_version(id);
        self.bump_mutation_epoch();
        self.scan_cache_note_attr(pre, id, name, cache_old.as_deref(), None);
        if record_observers && old_value.is_some() {
            queue_mutation(
                self,
                MutationRecord {
                    mutation_type: MutationType::Attributes,
                    target: id,
                    added_nodes: SmallVec::new(),
                    removed_nodes: SmallVec::new(),
                    previous_sibling: None,
                    next_sibling: None,
                    attribute_name: Some(Arc::from(name)),
                    attribute_namespace: None,
                    old_value,
                },
            );
        }
        true
    }

    /// KYVELIX-W445A: DOM `Node.textContent = text` setter routed through the
    /// Document mutation APIs (element/fragment: remove all children, then
    /// append one fresh text node when non-empty; text/comment/PI: replace
    /// the character data; other node kinds: no-op). Bumps wrapper/style
    /// versions and mutation epoch and queues MutationObserver records when
    /// observers are registered. Returns false for a vacant/freed node id.
    pub fn set_text_content(&mut self, id: NodeId, text: &str) -> bool {
        let Some(nt) = self.arena.node_type(id) else {
            return false;
        };
        match nt {
            crate::soa::NodeType::Element | crate::soa::NodeType::DocumentFragment => {
                let _ = self.clear_children(id);
                if !text.is_empty() {
                    let t = self.create_text(text);
                    if self.append_child(id, t).is_err() {
                        self.free_node(t);
                    }
                }
                true
            }
            crate::soa::NodeType::Text
            | crate::soa::NodeType::Comment
            | crate::soa::NodeType::ProcessingInstruction => {
                let record_observers = self.has_mutation_observers();
                let old_value = if record_observers {
                    self.node(id).map(|n| match &n.data {
                        NodeData::Text(s) | NodeData::Comment(s) => Arc::<str>::from(s.as_str()),
                        NodeData::ProcessingInstruction { data, .. } => Arc::<str>::from(data.as_str()),
                        _ => Arc::<str>::from(""),
                    })
                } else {
                    None
                };
                let pre = self.scan_cache_checkpoint();
                let changed = if let Some(node) = self.arena.node_mut(id) {
                    match &mut node.data {
                        NodeData::Text(s) | NodeData::Comment(s) => {
                            if *s != text {
                                *s = crate::inline_str::InlineStr::from_str(text);
                                true
                            } else {
                                false
                            }
                        }
                        NodeData::ProcessingInstruction { data, .. } => {
                            if *data != text {
                                *data = text.to_string();
                                true
                            } else {
                                false
                            }
                        }
                        _ => false,
                    }
                } else {
                    false
                };
                if changed {
                    self.arena.bump_wrapper_version(id);
                    self.arena.bump_style_version(id);
                    self.bump_mutation_epoch();
                    self.scan_cache_note_text(pre);
                    if record_observers {
                        queue_mutation(
                            self,
                            MutationRecord {
                                mutation_type: MutationType::CharacterData,
                                target: id,
                                added_nodes: SmallVec::new(),
                                removed_nodes: SmallVec::new(),
                                previous_sibling: None,
                                next_sibling: None,
                                attribute_name: None,
                                attribute_namespace: None,
                                old_value,
                            },
                        );
                    }
                }
                true
            }
            _ => true,
        }
    }

    /// KYVELIX-W421A: explicitly bump a node's wrapper version (e.g. after a
    /// direct `node_mut` text/attr write outside the Document helpers).
    pub fn bump_wrapper_version(&mut self, id: NodeId) -> u32 {
        let pre = self.scan_cache_checkpoint();
        let v = self.arena.bump_wrapper_version(id);
        if v != 0 {
            self.bump_mutation_epoch();
            self.scan_cache_note_full(pre);
        }
        v
    }

    /// KYVELIX-W421A: per-node wrapper version (0 for fresh nodes).
    pub fn wrapper_version(&self, id: NodeId) -> u32 {
        self.arena.wrapper_version(id)
    }

    /// KYVELIX-W430A: document-wide mutation epoch (0 for a fresh document).
    pub fn mutation_epoch(&self) -> u32 {
        self.mutation_epoch
    }

    /// KYVELIX-W430A: bump the document mutation epoch (never returns to 0
    /// on wrap; callers outside `Document` mutation helpers — e.g. custom
    /// mirroring code — can call this explicitly).
    pub(crate) fn bump_mutation_epoch(&mut self) -> u32 {
        let next = self.mutation_epoch.wrapping_add(1);
        if next == 0 {
            // Epoch wrap: clear cached data so a stale epoch-1 entry can
            // never be mistaken for the new epoch 1.
            self.mutation_epoch = 1;
            let arena_seq = self.arena.mutation_seq();
            let element_seq = crate::element::element_mutation_seq();
            let cache = self
                .scan_cache
                .get_mut()
                .unwrap_or_else(|e| e.into_inner());
            cache.clear_data();
            cache.epoch = 1;
            cache.arena_seq = arena_seq;
            cache.element_seq = element_seq;
        } else {
            self.mutation_epoch = next;
        }
        self.mutation_epoch
    }

    // ------------------------------------------------------------------
    // KYVELIX-W582A: incremental scan-cache invalidation. Document-routed
    // mutations are known down to the affected cache domains, so attribute
    // and text mutations no longer wipe every index/result cache, and
    // structural appends/removes update the order column and built index
    // buckets incrementally. Unknown/direct low-level mutations still take
    // the conservative full-clear path in `ScanCache::ensure_epoch`.
    // ------------------------------------------------------------------

    #[inline]
    pub(crate) fn scan_cache_checkpoint(&self) -> (u32, u64, u64) {
        (
            self.mutation_epoch,
            self.arena.mutation_seq(),
            crate::element::element_mutation_seq(),
        )
    }

    #[inline]
    fn scan_cache_commit(
        cache: &mut ScanCache,
        epoch: u32,
        arena_seq: u64,
        element_seq: u64,
    ) {
        cache.epoch = epoch;
        cache.arena_seq = arena_seq;
        cache.element_seq = element_seq;
        cache.invalidations += 1;
    }

    /// First element node at or after `start` in document pre-order within
    /// `root` (used to locate a structural insertion point in the order map).
    fn first_element_at_or_after(&self, start: NodeId, root: NodeId) -> Option<NodeId> {
        let mut cur = Some(start);
        while let Some(id) = cur {
            if self.arena.node_type(id) == Some(crate::soa::NodeType::Element) {
                return Some(id);
            }
            cur = self.next_preorder_within(id, root);
        }
        None
    }

    /// First element node after `node`'s entire subtree, if any.
    fn first_element_after_subtree(&self, node: NodeId) -> Option<NodeId> {
        let root = self.document_element()?;
        let mut cur = node;
        while cur != root {
            if let Some(s) = self.arena.next_sibling(cur) {
                return self.first_element_at_or_after(s, root);
            }
            cur = self.arena.parent(cur)?;
        }
        None
    }

    fn collect_subtree_elements(&self, root: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        self.walk_elements_preorder(root, |id| out.push(id));
        out
    }

    fn scan_cache_note_attr(
        &mut self,
        pre: (u32, u64, u64),
        id: NodeId,
        name: &str,
        old_val: Option<&str>,
        new_val: Option<&str>,
    ) {
        let connected = self.is_connected(id);
        let post = self.scan_cache_checkpoint();
        let cache = self.scan_cache.get_mut().unwrap_or_else(|e| e.into_inner());
        if !(cache.epoch == pre.0 && cache.arena_seq == pre.1 && cache.element_seq == pre.2) {
            cache.clear_data();
        } else {
            cache.invalidate_results();
            cache.invalidate_attr_scan_name(name);
            if name.eq_ignore_ascii_case("style") || name.eq_ignore_ascii_case("hidden") {
                cache.invalidate_visible_text();
            }
            if connected && cache.order_valid && cache.rank_of(id).is_none() {
                // Connected node missing from the order map (hand-built tree):
                // fall back to a full rebuild for correctness.
                cache.clear_data();
            } else if connected {
                if name == "class" {
                    if cache.class_index.is_some() {
                        let old_tokens: Vec<&str> =
                            old_val.unwrap_or("").split_whitespace().collect();
                        let new_tokens: Vec<&str> =
                            new_val.unwrap_or("").split_whitespace().collect();
                        if old_tokens != new_tokens {
                            let ranks: &[u32] = &cache.order_rank;
                            if let Some(map) = cache.class_index.as_mut() {
                                for tok in &old_tokens {
                                    if !new_tokens.contains(tok) {
                                        index_remove(map, tok, id, ranks);
                                    }
                                }
                            }
                            let ranks: &[u32] = &cache.order_rank;
                            if let Some(map) = cache.class_index.as_mut() {
                                for tok in &new_tokens {
                                    if !old_tokens.contains(tok) {
                                        index_insert(map, tok, id, ranks);
                                    }
                                }
                            }
                        }
                    }
                } else if name == "id" {
                    if cache.id_index.is_some() && old_val != new_val {
                        let ranks: &[u32] = &cache.order_rank;
                        if let Some(map) = cache.id_index.as_mut() {
                            if let Some(old) = old_val {
                                index_remove(map, old, id, ranks);
                            }
                        }
                        let ranks: &[u32] = &cache.order_rank;
                        if let Some(map) = cache.id_index.as_mut() {
                            if let Some(new) = new_val {
                                index_insert(map, new, id, ranks);
                            }
                        }
                    }
                } else if name == "name" {
                    if cache.name_index.is_some() && old_val != new_val {
                        let ranks: &[u32] = &cache.order_rank;
                        if let Some(map) = cache.name_index.as_mut() {
                            if let Some(old) = old_val {
                                index_remove(map, old, id, ranks);
                            }
                        }
                        let ranks: &[u32] = &cache.order_rank;
                        if let Some(map) = cache.name_index.as_mut() {
                            if let Some(new) = new_val {
                                index_insert(map, new, id, ranks);
                            }
                        }
                    }
                }
            }
        }
        Self::scan_cache_commit(cache, post.0, post.1, post.2);
    }

    fn scan_cache_note_text(&mut self, pre: (u32, u64, u64)) {
        let post = self.scan_cache_checkpoint();
        let cache = self.scan_cache.get_mut().unwrap_or_else(|e| e.into_inner());
        if !(cache.epoch == pre.0 && cache.arena_seq == pre.1 && cache.element_seq == pre.2) {
            cache.clear_data();
        } else {
            // Character data can change :empty matching and cached text, but
            // never element membership/order or attribute scans.
            cache.invalidate_results();
            cache.invalidate_text();
        }
        Self::scan_cache_commit(cache, post.0, post.1, post.2);
    }

    fn scan_cache_note_structure_add(
        &mut self,
        pre: (u32, u64, u64),
        parent: NodeId,
        child: NodeId,
        is_connected: bool,
    ) {
        let elem_ids = if is_connected {
            self.collect_subtree_elements(child)
        } else {
            Vec::new()
        };
        let next_elem = if is_connected && !elem_ids.is_empty() {
            self.first_element_after_subtree(parent)
        } else {
            None
        };
        let post = self.scan_cache_checkpoint();
        let arena_len = self.arena.len();
        let cache = self.scan_cache.get_mut().unwrap_or_else(|e| e.into_inner());
        if !(cache.epoch == pre.0 && cache.arena_seq == pre.1 && cache.element_seq == pre.2) {
            cache.clear_data();
        } else {
            cache.invalidate_results();
            cache.invalidate_text();
            cache.invalidate_attr_scan_all();
            if is_connected && !elem_ids.is_empty() && cache.order_valid {
                let parent_in_order = cache.rank_of(parent).is_some();
                let pos = if parent_in_order {
                    match next_elem {
                        Some(e) => cache.rank_of(e),
                        None => Some(cache.all_elements.len()),
                    }
                } else {
                    None
                };
                if let Some(pos) = pos {
                    let n = elem_ids.len();
                    for (i, &eid) in elem_ids.iter().enumerate() {
                        cache.all_elements.insert(pos + i, eid);
                    }
                    if cache.order_rank.len() < arena_len {
                        cache.order_rank.resize(arena_len, u32::MAX);
                    }
                    for i in pos..cache.all_elements.len() {
                        let id = cache.all_elements[i];
                        if let Some(slot) = cache.order_rank.get_mut(id.0 as usize) {
                            *slot = i as u32;
                        }
                    }
                    let _ = n;
                    for &eid in &elem_ids {
                        let node = self.arena.node(eid);
                        let tag = node.and_then(|n| n.tag_name());
                        let cls = node.and_then(|n| n.get_attr("class"));
                        let name = node.and_then(|n| n.get_attr("name"));
                        let idv = node.and_then(|n| n.get_attr("id"));
                        let ranks: &[u32] = &cache.order_rank;
                        if let Some(map) = cache.tag_index.as_mut() {
                            if let Some(tag) = tag {
                                let lower;
                                let key: &str = if tag.bytes().any(|b| b.is_ascii_uppercase())
                                {
                                    lower = tag.to_ascii_lowercase();
                                    &lower
                                } else {
                                    tag
                                };
                                index_insert(map, key, eid, ranks);
                            }
                        }
                        let ranks: &[u32] = &cache.order_rank;
                        if let Some(map) = cache.class_index.as_mut() {
                            if let Some(cls) = cls {
                                for tok in cls.split_whitespace() {
                                    index_insert(map, tok, eid, ranks);
                                }
                            }
                        }
                        let ranks: &[u32] = &cache.order_rank;
                        if let Some(map) = cache.name_index.as_mut() {
                            if let Some(name) = name {
                                index_insert(map, name, eid, ranks);
                            }
                        }
                        let ranks: &[u32] = &cache.order_rank;
                        if let Some(map) = cache.id_index.as_mut() {
                            if let Some(idv) = idv {
                                index_insert(map, idv, eid, ranks);
                            }
                        }
                    }
                } else {
                    cache.clear_data();
                }
            }
        }
        Self::scan_cache_commit(cache, post.0, post.1, post.2);
    }

    fn scan_cache_note_structure_remove(
        &mut self,
        pre: (u32, u64, u64),
        child: NodeId,
        was_connected: bool,
    ) {
        let elem_ids = if was_connected {
            self.collect_subtree_elements(child)
        } else {
            Vec::new()
        };
        let post = self.scan_cache_checkpoint();
        let cache = self.scan_cache.get_mut().unwrap_or_else(|e| e.into_inner());
        if !(cache.epoch == pre.0 && cache.arena_seq == pre.1 && cache.element_seq == pre.2) {
            cache.clear_data();
        } else {
            cache.invalidate_results();
            cache.invalidate_text();
            cache.invalidate_attr_scan_all();
            if was_connected && !elem_ids.is_empty() && cache.order_valid {
                let mut ok = true;
                let start = match cache.rank_of(elem_ids[0]) {
                    Some(s) => s,
                    None => {
                        ok = false;
                        0
                    }
                };
                if ok {
                    for (i, &eid) in elem_ids.iter().enumerate() {
                        if cache.rank_of(eid) != Some(start + i)
                            || cache.all_elements.get(start + i) != Some(&eid)
                        {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    // Remove from built index buckets using pre-removal ranks.
                    for &eid in &elem_ids {
                        let node = self.arena.node(eid);
                        let tag = node.and_then(|n| n.tag_name());
                        let cls = node.and_then(|n| n.get_attr("class"));
                        let name = node.and_then(|n| n.get_attr("name"));
                        let idv = node.and_then(|n| n.get_attr("id"));
                        let ranks: &[u32] = &cache.order_rank;
                        if let Some(map) = cache.tag_index.as_mut() {
                            if let Some(tag) = tag {
                                let lower;
                                let key: &str = if tag.bytes().any(|b| b.is_ascii_uppercase())
                                {
                                    lower = tag.to_ascii_lowercase();
                                    &lower
                                } else {
                                    tag
                                };
                                index_remove(map, key, eid, ranks);
                            }
                        }
                        let ranks: &[u32] = &cache.order_rank;
                        if let Some(map) = cache.class_index.as_mut() {
                            if let Some(cls) = cls {
                                for tok in cls.split_whitespace() {
                                    index_remove(map, tok, eid, ranks);
                                }
                            }
                        }
                        let ranks: &[u32] = &cache.order_rank;
                        if let Some(map) = cache.name_index.as_mut() {
                            if let Some(name) = name {
                                index_remove(map, name, eid, ranks);
                            }
                        }
                        let ranks: &[u32] = &cache.order_rank;
                        if let Some(map) = cache.id_index.as_mut() {
                            if let Some(idv) = idv {
                                index_remove(map, idv, eid, ranks);
                            }
                        }
                    }
                    let n = elem_ids.len();
                    cache.all_elements.drain(start..start + n);
                    for &eid in &elem_ids {
                        if let Some(slot) = cache.order_rank.get_mut(eid.0 as usize) {
                            *slot = u32::MAX;
                        }
                    }
                    for i in start..cache.all_elements.len() {
                        let id = cache.all_elements[i];
                        if let Some(slot) = cache.order_rank.get_mut(id.0 as usize) {
                            *slot = i as u32;
                        }
                    }
                } else {
                    cache.clear_data();
                }
            }
        }
        Self::scan_cache_commit(cache, post.0, post.1, post.2);
    }

    pub(crate) fn scan_cache_note_full(&mut self, pre: (u32, u64, u64)) {
        let post = self.scan_cache_checkpoint();
        let cache = self.scan_cache.get_mut().unwrap_or_else(|e| e.into_inner());
        let _ = pre;
        cache.clear_data();
        Self::scan_cache_commit(cache, post.0, post.1, post.2);
    }

    pub fn with_url(url: Url) -> Self {
        let mut doc = Self::new();
        doc.url = Some(url);
        doc
    }

    fn allocate_node(&mut self, node: Node) -> NodeId {
        self.arena.alloc(node)
    }

    pub fn create_element(&mut self, tag: &str) -> NodeId {
        let elem = ElementData::from_tag_str_lower_interned(tag, &mut self.interner);
        let id = self.allocate_node(Node::new(NodeData::Element(elem)));
        self.maybe_set_document_element_hint(id, tag);
        id
    }

    /// KYVELIX-W447A: parser fast path — allocate an already-built element
    /// payload (tag + attributes filled in before insertion) without a
    /// second `node_mut` lookup or per-attribute cache invalidation.
    pub(crate) fn create_element_data(&mut self, elem: ElementData) -> NodeId {
        let is_html = self.document_element_hint.is_none() && elem.tag_name == "html";
        let id = self
            .arena
            .alloc_parse(crate::soa::NodeType::Element, Node::new(NodeData::Element(elem)));
        if is_html {
            self.document_element_hint = Some(id);
            self.bump_mutation_epoch();
        }
        id
    }

    /// KYVELIX-W471A: parser text-node fast path taking the tokenizer's
    /// compact InlineStr directly (short text stays inline, no heap alloc).
    pub(crate) fn create_text_inline_parse(&mut self, mut content: crate::inline_str::InlineStr) -> NodeId {
        if content.capacity() > content.len() + 32 {
            content.shrink_to_fit();
        }
        self.arena
            .alloc_parse(crate::soa::NodeType::Text, Node::new(NodeData::Text(content)))
    }

    pub(crate) fn create_text_char_parse(&mut self, c: char) -> NodeId {
        self.arena.alloc_parse(
            crate::soa::NodeType::Text,
            Node::new(NodeData::Text(crate::inline_str::InlineStr::from_char(c))),
        )
    }

    /// KYVELIX-W400A: owned-element creation — moves the tokenizer's name
    /// buffer into the payload (no second allocation, lowercased in place).
    pub fn create_element_owned(&mut self, tag: String) -> NodeId {
        let is_html = tag.eq_ignore_ascii_case("html");
        let elem = ElementData::from_tag_str_lower_interned(&tag, &mut self.interner);
        let id = self.allocate_node(Node::new(NodeData::Element(elem)));
        if self.document_element_hint.is_none() && is_html {
            self.document_element_hint = Some(id);
            self.bump_mutation_epoch();
        }
        id
    }

    pub fn create_text(&mut self, content: &str) -> NodeId {
        let node = Node::text(content);
        self.allocate_node(node)
    }

    /// KYVELIX-W400A: move an existing text buffer into the node, trimming
    /// over-capacity buffers built char-by-char (rawtext/comments) so the
    /// retained storage stays exact.
    pub fn create_text_owned(&mut self, mut content: String) -> NodeId {
        // KYVELIX-W435A: don't pay a shrink realloc for a small (<32 B)
        // capacity overshoot from entity/rawtext buffers; exact-size token
        // buffers are already tight and char-built buffers still shrink.
        if content.capacity() > content.len() + 32 {
            content.shrink_to_fit();
        }
        self.allocate_node(Node::text_owned(content))
    }

    /// KYVELIX-W400A: a one-character text node without the `c.to_string()`
    /// temporary (the tokenizer's per-character fallback path).
    pub fn create_text_char(&mut self, c: char) -> NodeId {
        let node = Node::new(NodeData::Text(crate::inline_str::InlineStr::from_char(c)));
        self.allocate_node(node)
    }

    pub fn create_comment(&mut self, content: &str) -> NodeId {
        let node = Node::comment(content);
        self.allocate_node(node)
    }

    pub fn create_comment_owned(&mut self, mut content: String) -> NodeId {
        if content.capacity() > content.len() {
            content.shrink_to_fit();
        }
        self.allocate_node(Node::comment_owned(content))
    }

    pub fn create_doctype(&mut self, name: &str, public_id: &str, system_id: &str) -> NodeId {
        let node = Node::doctype(name, public_id, system_id);
        self.allocate_node(node)
    }

    pub fn create_doctype_owned(&mut self, name: String, public_id: String, system_id: String) -> NodeId {
        self.allocate_node(Node::doctype_owned(name, public_id, system_id))
    }

    /// KYVELIX-W79A: allocate a DocumentFragment node (template contents).
    pub fn create_fragment(&mut self) -> NodeId {
        let node = Node::new(NodeData::DocumentFragment);
        self.allocate_node(node)
    }

    /// KYVELIX-W124A: allocate a processing-instruction node
    /// (`<?target data?>`).
    pub fn create_processing_instruction(&mut self, target: &str, data: &str) -> NodeId {
        let node = Node::processing_instruction(target, data);
        self.allocate_node(node)
    }

    pub fn create_processing_instruction_owned(&mut self, target: String, data: String) -> NodeId {
        self.allocate_node(Node::processing_instruction_owned(target, data))
    }

    /// KYVELIX-W79A: create an element in a specific namespace (foreign
    /// content: SVG / MathML).
    pub fn create_element_ns(&mut self, tag: &str, ns: Option<&str>) -> NodeId {
        let mut elem = ElementData::from_tag_str_lower_interned(tag, &mut self.interner);
        elem.namespace = ns.map(|s| crate::name_str::NameStr::from_str_interned(s, &mut self.interner));
        let id = self.allocate_node(Node::new(NodeData::Element(elem)));
        self.maybe_set_document_element_hint(id, tag);
        id
    }

    /// KYVELIX-W393A: remember the first-created `html` element as the
    /// `document_element()` cache. Elements are never freed in a Document,
    /// so the first `html` slot is also the one the old slot-order scan
    /// returned.
    fn maybe_set_document_element_hint(&mut self, id: NodeId, tag: &str) {
        if self.document_element_hint.is_none() && tag.eq_ignore_ascii_case("html") {
            self.document_element_hint = Some(id);
            // KYVELIX-W460A: document_element() result changed -> invalidate
            // any cached document-root query results.
            self.bump_mutation_epoch();
        }
    }

    pub fn append_child(&mut self, parent: NodeId, child: NodeId) -> Result<(), DomError> {
        let is_connected = self.is_connected(parent);

        // First, check if child already has a parent
        if self.arena.parent(child).is_some() {
            return Err(DomError::HierarchyRequest);
        }
        if self.arena.node(child).is_none() || self.arena.node(parent).is_none() {
            return Err(DomError::NotFound);
        }
        // KYVELIX-W631A: reject an inclusive ancestor of `parent` as the child.
        // The document element has no parent column (it lives in
        // `document_children`), so the detached check above cannot catch it;
        // without this guard `parent.appendChild(documentElement)` on a
        // descendant builds a cycle and every later ancestor/pre-order walk
        // (propagate_connected, next_preorder_within, …) spins forever.
        if child == parent || self.is_ancestor_of(child, parent) {
            return Err(DomError::HierarchyRequest);
        }
        self.append_child_unchecked(parent, child, is_connected);
        Ok(())
    }

    /// KYVELIX-W575A: infallible append body for callers that have already
    /// validated parent/child existence and that `child` is detached. Keeps
    /// `replace_children` mutation phase atomic-safe (no mid-list error).
    fn append_child_unchecked(&mut self, parent: NodeId, child: NodeId, is_connected: bool) {
        let pre = self.scan_cache_checkpoint();
        // Get parent's last child before mutation
        let last_sibling = self.arena.last_child(parent);

        // Update child's parent and flags (hot columns)
        self.arena.set_parent(child, Some(parent));
        self.arena.set_prev_sibling(child, last_sibling);

        // Update last sibling's next_sibling
        if let Some(last) = last_sibling {
            self.arena.set_next_sibling(last, Some(child));
        }

        // Add child to parent's children column (maintains child_index).
        self.arena.push_child(parent, child);
        // KYVELIX-W393A: maintain the O(1) element ordinal/count columns.
        // KYVELIX-W568A: stored ordinals are absolute (base + relative).
        if self.arena.node_type(child) == Some(crate::soa::NodeType::Element) {
            let base = self.arena.element_base(parent);
            let n = self.arena.element_count(parent) + 1;
            self.arena.set_element_count(parent, n);
            self.arena.set_element_index(child, n + base);
        }

        if is_connected {
            self.propagate_connected(child);
        } else {
            // KYVELIX-W582A: detached subtrees must stay disconnected in the
            // flag column (previously CONNECTED was set unconditionally).
            self.propagate_disconnected(child);
        }
        self.arena.bump_style_version(parent);
        self.arena.bump_style_version(child);
        self.bump_mutation_epoch();
        self.scan_cache_note_structure_add(pre, parent, child, is_connected);
        if self.has_mutation_observers() {
            queue_mutation(
                self,
                MutationRecord {
                    mutation_type: MutationType::ChildList,
                    target: parent,
                    added_nodes: smallvec::smallvec![child],
                    removed_nodes: SmallVec::new(),
                    previous_sibling: last_sibling,
                    next_sibling: None,
                    attribute_name: None,
                    attribute_namespace: None,
                    old_value: None,
                },
            );
        }
    }

    /// KYVELIX-W435A: parser fast path — `child` is a freshly created,
    /// detached node with no children (the parser never inserts an existing
    /// node). Identical observable state to `append_child` (parent/sibling
    /// columns, CONNECTED flag, element ordinal/count, wrapper versions,
    /// mutation epoch) without the redundant validation/lookup passes.
    pub(crate) fn append_child_fresh(&mut self, parent: NodeId, child: NodeId) {
        self.append_child_fresh_kind(parent, child, false);
    }

    /// KYVELIX-W447A: parser fast path for an element child (always updates
    /// the element ordinal/count columns; skips the node_type lookup).
    pub(crate) fn append_child_fresh_element(&mut self, parent: NodeId, child: NodeId) {
        self.append_child_fresh_kind(parent, child, true);
    }

    /// KYVELIX-W447A: parser fast path for a text child (never touches the
    /// element ordinal/count columns or node_type column).
    pub(crate) fn append_child_fresh_text(&mut self, parent: NodeId, child: NodeId) {
        self.append_child_fresh_kind(parent, child, false);
    }

    #[inline]
    fn append_child_fresh_kind(&mut self, parent: NodeId, child: NodeId, is_element: bool) {
        debug_assert!(self.arena.parent(child).is_none());
        let arena = &mut self.arena;
        let p = parent.0 as usize;
        let c = child.0 as usize;
        debug_assert!(p < arena.node_type_array.len() && c < arena.node_type_array.len());
        // SAFETY: parser-created parent/child ids are live slots in the
        // arena (debug_assert above; the parser never frees nodes).
        unsafe {
            let ch = arena.children_array.get_unchecked_mut(p);
            let last_sibling = ch.last().copied();
            *arena.parent_index_array.get_unchecked_mut(c) = parent.0;
            *arena.flags_array.get_unchecked_mut(c) = NodeFlags::CONNECTED.bits() as u8;
            *arena.prev_sibling_array.get_unchecked_mut(c) =
                last_sibling.map(|s| s.0).unwrap_or(crate::soa::NONE);
            if let Some(last) = last_sibling {
                *arena.next_sibling_array.get_unchecked_mut(last.0 as usize) = child.0;
            }
            let idx = ch.len();
            ch.push(child);
            *arena.child_index_array.get_unchecked_mut(c) = idx as u32;
            if is_element {
                let base = arena.element_base_array.get(p).copied().unwrap_or(0);
                let ec = arena.element_count_array.get_unchecked_mut(p);
                *ec += 1;
                *arena.element_index_array.get_unchecked_mut(c) = *ec + base;
            }
        }
        // KYVELIX-W447A: parser-only path — no observers/journal exist while
        // parsing (parse_html_into clears them), so the mutation epoch is
        // left untouched here. KYVELIX-W460A: still bump the low-level
        // mutation counter so a parser fast-path insert on a non-cleared
        // document invalidates scan caches.
        self.arena.bump_mutation_seq();
    }

    /// KYVELIX-W79A: insert `child` into `parent` immediately before
    /// `ref_child` (foster parenting in the HTML parser). `ref_child == None`
    /// appends. Maintains the same hot-column invariants as `append_child`.
    pub fn insert_before(&mut self, parent: NodeId, child: NodeId, ref_child: Option<NodeId>) -> Result<(), DomError> {
        let is_connected = self.is_connected(parent);
        if self.arena.parent(child).is_some() {
            return Err(DomError::HierarchyRequest);
        }
        if self.arena.node(child).is_none() || self.arena.node(parent).is_none() {
            return Err(DomError::NotFound);
        }
        // KYVELIX-W631A: same inclusive-ancestor guard as `append_child` —
        // inserting an ancestor (notably the parent-less document element)
        // under its own descendant would create a tree cycle.
        if child == parent || self.is_ancestor_of(child, parent) {
            return Err(DomError::HierarchyRequest);
        }
        let pre = self.scan_cache_checkpoint();
        let ref_child = match ref_child {
            Some(r) if self.arena.parent(r) == Some(parent) => Some(r),
            _ => None,
        };
        let prev_sibling = match ref_child {
            Some(r) => self.arena.prev_sibling(r),
            None => self.arena.last_child(parent),
        };
        self.arena.set_parent(child, Some(parent));
        self.arena.set_prev_sibling(child, prev_sibling);
        self.arena.set_next_sibling(child, ref_child);
        if let Some(prev) = prev_sibling {
            self.arena.set_next_sibling(prev, Some(child));
        }
        if let Some(r) = ref_child {
            self.arena.set_prev_sibling(r, Some(child));
        }
        // Splice into the children column at the ref position. The
        // child_index column makes the ref's position O(1).
        let idx = ref_child
            .map(|r| self.arena.child_index(r) as usize)
            .unwrap_or_else(|| self.arena.children(parent).map(|c| c.len()).unwrap_or(0));
        self.arena.insert_child_at(parent, idx, child);
        // KYVELIX-W393A: maintain element ordinals/counts after the splice.
        if self.arena.node_type(child) == Some(crate::soa::NodeType::Element) {
            let base = self.arena.element_base(parent);
            let n = self.arena.element_count(parent) + 1;
            self.arena.set_element_count(parent, n);
            let mut ord = 0u32;
            // Count element children before idx to seed the ordinal.
            let mut i = idx;
            while i > 0 {
                let prev = match self.arena.children(parent) {
                    Some(ch) => ch[i - 1],
                    None => break,
                };
                let o = self.arena.element_index(prev);
                if o > 0 {
                    ord = o;
                    break;
                }
                i -= 1;
            }
            let len = self.arena.children(parent).map(|c| c.len()).unwrap_or(0);
            for j in idx..len {
                let c = match self.arena.children(parent) {
                    Some(ch) => ch[j],
                    None => break,
                };
                if self.arena.node_type(c) == Some(crate::soa::NodeType::Element) {
                    ord += 1;
                    self.arena.set_element_index(c, ord + base);
                }
            }
        }
        if is_connected {
            self.propagate_connected(child);
        } else {
            self.propagate_disconnected(child);
        }
        self.arena.bump_style_version(parent);
        self.arena.bump_style_version(child);
        self.bump_mutation_epoch();
        self.scan_cache_note_full(pre);
        if self.has_mutation_observers() {
            queue_mutation(
                self,
                MutationRecord {
                    mutation_type: MutationType::ChildList,
                    target: parent,
                    added_nodes: smallvec::smallvec![child],
                    removed_nodes: SmallVec::new(),
                    previous_sibling: prev_sibling,
                    next_sibling: ref_child,
                    attribute_name: None,
                    attribute_namespace: None,
                    old_value: None,
                },
            );
        }
        Ok(())
    }

    pub fn remove_child(&mut self, parent: NodeId, child: NodeId) -> Result<(), DomError> {
        // Check parent-child relationship first
        if self.arena.parent(child) != Some(parent) {
            return Err(DomError::NotFound);
        }
        self.remove_child_unchecked(parent, child);
        Ok(())
    }

    /// KYVELIX-W575A: infallible removal body for callers that already know
    /// `parent(child) == Some(parent)` (`replace_children` validates first).
    fn remove_child_unchecked(&mut self, parent: NodeId, child: NodeId) {
        let pre = self.scan_cache_checkpoint();
        let was_connected = self.is_connected(parent);
        // Get prev/next siblings before mutation
        let (prev_sibling, next_sibling) = (
            self.arena.prev_sibling(child),
            self.arena.next_sibling(child),
        );

        // Update prev sibling's next_sibling
        if let Some(prev) = prev_sibling {
            self.arena.set_next_sibling(prev, next_sibling);
        }

        // Update next sibling's prev_sibling
        if let Some(next) = next_sibling {
            self.arena.set_prev_sibling(next, prev_sibling);
        }

        // KYVELIX-W393A: remove from the children column by cached index —
        // tail removals are O(1) instead of an O(children) retain scan.
        let mut idx = self.arena.child_index(child) as usize;
        let valid = self
            .arena
            .children(parent)
            .map(|c| c.get(idx) == Some(&child))
            .unwrap_or(false);
        if !valid {
            idx = self
                .arena
                .children(parent)
                .and_then(|c| c.iter().position(|&x| x == child))
                .unwrap_or(usize::MAX);
        }
        let known = idx != usize::MAX;
        let head_removal = known && idx == 0;
        let shift_from = if known {
            self.arena.remove_child_at(parent, idx);
            idx
        } else {
            // Fallback (child missing from the column): heal, keeping order.
            self.arena.retain_children(parent, |id| id != child);
            0
        };
        // Maintain element ordinals/counts: shift followers down.
        // KYVELIX-W568A: a known head-element pop only advances the parent's
        // element base (O(1)) — followers' absolute ordinals are unchanged.
        let base = self.arena.element_base(parent);
        if self.arena.node_type(child) == Some(crate::soa::NodeType::Element) {
            let n = self.arena.element_count(parent).saturating_sub(1);
            self.arena.set_element_count(parent, n);
            // KYVELIX-W575A: when the last element child is removed, reset the
            // absolute ordinal base (no live element can reference it, and
            // repeated head pops must not grow the base without bound).
            if n == 0 {
                self.arena.set_element_base(parent, 0);
            } else if head_removal {
                self.arena.set_element_base(parent, base + 1);
            } else {
                let len = self.arena.children(parent).map(|c| c.len()).unwrap_or(0);
                if shift_from == 0 {
                    // Re-derive all ordinals when the removal index was unknown.
                    let mut ord = 0u32;
                    for j in 0..len {
                        let c = match self.arena.children(parent) {
                            Some(ch) => ch[j],
                            None => break,
                        };
                        if self.arena.node_type(c) == Some(crate::soa::NodeType::Element) {
                            ord += 1;
                            self.arena.set_element_index(c, ord + base);
                        }
                    }
                } else {
                    for j in shift_from.min(len)..len {
                        let c = match self.arena.children(parent) {
                            Some(ch) => ch[j],
                            None => break,
                        };
                        let o = self.arena.element_index(c);
                        if o > 0 {
                            self.arena.set_element_index(c, o - 1 + base);
                        }
                    }
                }
            }
        }
        self.arena.set_element_index(child, 0);

        // Clear child's links
        self.arena.set_parent(child, None);
        self.arena.set_prev_sibling(child, None);
        self.arena.set_next_sibling(child, None);
        self.arena.set_flags(child, self.arena.flags(child) - NodeFlags::CONNECTED);

        self.propagate_disconnected(child);
        self.arena.bump_style_version(parent);
        self.arena.bump_style_version(child);
        self.bump_mutation_epoch();
        self.scan_cache_note_structure_remove(pre, child, was_connected);
        if self.has_mutation_observers() {
            queue_mutation(
                self,
                MutationRecord {
                    mutation_type: MutationType::ChildList,
                    target: parent,
                    added_nodes: SmallVec::new(),
                    removed_nodes: smallvec::smallvec![child],
                    previous_sibling: prev_sibling,
                    next_sibling,
                    attribute_name: None,
                    attribute_namespace: None,
                    old_value: None,
                },
            );
        }
    }

    /// KYVELIX-W568A: bulk detach all children of `parent` in O(children +
    /// observer dispatch). Emits the exact same per-child observer records
    /// in the same order as removing each child via `remove_child` in tree
    /// order (previous_sibling=None, next_sibling=following child), bumps
    /// the same wrapper/style/mutation-epoch counters and propagates the
    /// disconnected flag, but clears the child list in place in O(1) head
    /// reset (no per-child Vec shifts; capacity retained for later appends).
    pub fn clear_children(&mut self, parent: NodeId) -> Result<(), DomError> {
        if self.arena.node(parent).is_none() {
            return Err(DomError::NotFound);
        }
        let p = parent.0 as usize;
        let head = self
            .arena
            .child_head_array
            .get(p)
            .copied()
            .unwrap_or(0) as usize;
        let live_len = self
            .arena
            .children_array
            .get(p)
            .map(|c| c.len().saturating_sub(head))
            .unwrap_or(0);
        if live_len == 0 {
            return Ok(());
        }
        let pre = self.scan_cache_checkpoint();
        let record_observers = self.has_mutation_observers();
        // Element columns: no live element children remain.
        self.arena.set_element_count(parent, 0);
        self.arena.set_element_base(parent, 0);
        for i in 0..live_len {
            let child = self.arena.children_array[p][head + i];
            let next_sibling = if i + 1 < live_len {
                Some(self.arena.children_array[p][head + i + 1])
            } else {
                None
            };
            if let Some(slot) = self.arena.child_index_array.get_mut(child.0 as usize) {
                *slot = 0;
            }
            self.arena.set_parent(child, None);
            self.arena.set_prev_sibling(child, None);
            self.arena.set_next_sibling(child, None);
            self.arena.set_flags(child, self.arena.flags(child) - NodeFlags::CONNECTED);
            self.arena.set_element_index(child, 0);
            self.propagate_disconnected(child);
            self.arena.bump_style_version(parent);
            self.arena.bump_style_version(child);
            self.arena.bump_wrapper_version(parent);
            self.arena.bump_wrapper_version(child);
            self.bump_mutation_epoch();
            if record_observers {
                queue_mutation(
                    self,
                    MutationRecord {
                        mutation_type: MutationType::ChildList,
                        target: parent,
                        added_nodes: SmallVec::new(),
                        removed_nodes: smallvec::smallvec![child],
                        previous_sibling: None,
                        next_sibling,
                        attribute_name: None,
                        attribute_namespace: None,
                        old_value: None,
                    },
                );
            }
        }
        // Clear in place (SmallVec::clear retains the heap capacity so a
        // subsequent append/insert does not re-grow).
        self.arena.children_array[p].clear();
        if let Some(h) = self.arena.child_head_array.get_mut(p) {
            *h = 0;
        }
        self.arena.bump_mutation_seq();
        self.scan_cache_note_full(pre);
        Ok(())
    }

    /// KYVELIX-W568A: DOM ParentNode `replaceChildren` (bulk, O(removed +
    /// added)): validates all new nodes up front, detaches the parent's
    /// existing children in tree order (per-child records), moves any
    /// pre-inserted new nodes out of their old parents (record on the old
    /// parent), then appends the new nodes in order (record per append).
    /// Detached nodes are simply adopted; duplicate new nodes keep their
    /// last occurrence (sequential move-to-end semantics).
    pub fn replace_children(
        &mut self,
        parent: NodeId,
        new_children: &[NodeId],
    ) -> Result<(), DomError> {
        if self.arena.node(parent).is_none() {
            return Err(DomError::NotFound);
        }
        for &n in new_children {
            if self.arena.node(n).is_none() {
                return Err(DomError::NotFound);
            }
            if n == parent || self.is_ancestor_of(n, parent) {
                return Err(DomError::HierarchyRequest);
            }
            // KYVELIX-W575A: validate move sources up front too (atomic-safe:
            // no fallible operation after the first mutation).
            if let Some(old_parent) = self.arena.parent(n) {
                if self.arena.node(old_parent).is_none() {
                    return Err(DomError::NotFound);
                }
            }
        }
        // KYVELIX-W575A: deduplicate keeping the last occurrence using an
        // index vector sized to the input child list (O(k) memory, never
        // proportional to arena.len()). Positions are unique afterwards, so
        // sorting ascending restores last-occurrence order.
        let positions: Vec<u32> = if new_children.len() > 1 {
            let mut order: Vec<u32> = (0..new_children.len() as u32).collect();
            order.sort_unstable_by(|&a, &b| {
                new_children[a as usize]
                    .0
                    .cmp(&new_children[b as usize].0)
                    .then(a.cmp(&b))
            });
            let mut w = 0usize;
            let mut i = 0usize;
            while i < order.len() {
                let id = new_children[order[i] as usize].0;
                let mut last = order[i];
                i += 1;
                while i < order.len() && new_children[order[i] as usize].0 == id {
                    last = order[i];
                    i += 1;
                }
                order[w] = last;
                w += 1;
            }
            order.truncate(w);
            order.sort_unstable();
            order
        } else {
            (0..new_children.len() as u32).collect()
        };
        // All fallible checks are complete; the mutation phase below cannot
        // fail midway (detach/append use the pre-validated infallible paths).
        self.clear_children(parent)?;
        let is_connected = self.is_connected(parent);
        for &pos in &positions {
            let n = new_children[pos as usize];
            if let Some(old_parent) = self.arena.parent(n) {
                self.remove_child_unchecked(old_parent, n);
            }
            self.append_child_unchecked(parent, n, is_connected);
        }
        Ok(())
    }

    fn is_ancestor_of(&self, ancestor: NodeId, mut node: NodeId) -> bool {
        loop {
            if node == ancestor {
                return true;
            }
            match self.arena.parent(node) {
                Some(p) => node = p,
                None => return false,
            }
        }
    }

    fn propagate_connected(&mut self, root: NodeId) {
        // KYVELIX-W393A: leaves are the overwhelmingly common case — flag
        // them without allocating a traversal stack.
        if self.arena.children(root).map_or(true, |c| c.is_empty()) {
            self.arena.set_flags(root, self.arena.flags(root) | NodeFlags::CONNECTED);
            return;
        }
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            self.arena.set_flags(id, self.arena.flags(id) | NodeFlags::CONNECTED);
            if let Some(children) = self.arena.children(id) {
                stack.extend(children.iter().copied());
            }
        }
    }

    fn propagate_disconnected(&mut self, root: NodeId) {
        if self.arena.children(root).map_or(true, |c| c.is_empty()) {
            self.arena.set_flags(root, self.arena.flags(root) - NodeFlags::CONNECTED);
            return;
        }
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            self.arena.set_flags(id, self.arena.flags(id) - NodeFlags::CONNECTED);
            if let Some(children) = self.arena.children(id) {
                stack.extend(children.iter().copied());
            }
        }
    }

    pub fn node(&self, id: NodeId) -> Option<&Node> {
        self.arena.node(id)
    }

    /// KYVELIX-W460A: mutable node access bumps `mutation_epoch` eagerly
    /// (the caller may edit text/attrs through the returned `&mut Node`),
    /// so cached queries/text/attr scans can never go stale after a direct
    /// `node_mut` write. API unchanged (`Option<&mut Node>`).
    pub fn node_mut(&mut self, id: NodeId) -> Option<&mut Node> {
        if !self.arena.is_live(id) {
            return None;
        }
        self.bump_mutation_epoch();
        self.arena.node_mut(id)
    }

    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.arena.parent(id)
    }

    pub fn children(&self, id: NodeId) -> Option<&[NodeId]> {
        self.arena.children(id)
    }

    pub fn first_child(&self, id: NodeId) -> Option<NodeId> {
        self.arena.first_child(id)
    }

    pub fn last_child(&self, id: NodeId) -> Option<NodeId> {
        self.arena.last_child(id)
    }

    pub fn next_sibling(&self, id: NodeId) -> Option<NodeId> {
        self.arena.next_sibling(id)
    }

    pub fn prev_sibling(&self, id: NodeId) -> Option<NodeId> {
        self.arena.prev_sibling(id)
    }

    /// Style invalidation version of a node (SoA hot column, §16.1 seam).
    pub fn style_version(&self, id: NodeId) -> u32 {
        self.arena.style_version(id)
    }

    /// Bump a node's style invalidation version (§16.1 lazy-layout seam).
    pub fn bump_style_version(&mut self, id: NodeId) -> u32 {
        let pre = self.scan_cache_checkpoint();
        let v = self.arena.bump_style_version(id);
        // KYVELIX-W460A: style changes can alter inline visibility, which
        // feeds the visible-text cache -> bump the document epoch too.
        self.bump_mutation_epoch();
        self.scan_cache_note_full(pre);
        v
    }

    /// Number of allocated node slots (arena length).
    pub fn node_count(&self) -> usize {
        self.arena.len()
    }

    pub fn document_element(&self) -> Option<NodeId> {
        // KYVELIX-W393A: O(1) via the create-time cache. Fall back to the
        // slot-order scan only when no `html` element was ever created
        // through `create_element` (e.g. hand-built arenas).
        if let Some(id) = self.document_element_hint {
            if self.arena.node_type(id) == Some(crate::soa::NodeType::Element)
                && self.arena.node(id).and_then(|n| n.tag_name()) == Some("html")
            {
                return Some(id);
            }
        }
        (0..self.arena.len() as u32).find(|&i| {
            self.arena.node_type(NodeId(i)) == Some(crate::soa::NodeType::Element)
                && self.arena.node(NodeId(i)).and_then(|n| n.tag_name()) == Some("html")
        }).map(NodeId)
    }

    pub fn head(&self) -> Option<NodeId> {
        self.document_element().and_then(|html| {
            self.children(html)?.iter().copied().find(|id| self.node(*id).and_then(|n| n.tag_name()) == Some("head"))
        })
    }

    pub fn body(&self) -> Option<NodeId> {
        self.document_element().and_then(|html| {
            self.children(html)?.iter().copied().find(|id| self.node(*id).and_then(|n| n.tag_name()) == Some("body"))
        })
    }

    pub fn get_element_by_id(&self, id: &str) -> Option<NodeId> {
        // KYVELIX-W520A: the id index is maintained on id changes/free, but
        // remove_child only detaches (the node stays live). document
        // getElementById must only return connected elements, so validate
        // the CONNECTED flag on lookup (O(1)); re-attaching restores it.
        let node = *self.element_by_id.get(id)?;
        if self.is_connected(node) {
            Some(node)
        } else {
            None
        }
    }

    /// KYVELIX-W79A: the `content` DocumentFragment of a `<template>`
    /// element, if `template` is a template element created by the parser.
    pub fn template_content(&self, template: NodeId) -> Option<NodeId> {
        self.template_contents.get(&template).copied()
    }

    pub fn register_id(&mut self, id: &str, node: NodeId) {
        self.element_by_id.insert_str(id, node);
    }

    /// KYVELIX-W400A: compatibility entry point (id string already owned).
    pub fn register_id_owned(&mut self, id: String, node: NodeId) {
        self.element_by_id.insert_str(&id, node);
    }

    /// KYVELIX-W435A: register an element's `id` attribute straight from its
    /// payload (no intermediate String allocation).
    pub fn register_id_of_element(&mut self, element: NodeId) {
        let id_opt = self.arena.node(element).and_then(|n| n.id());
        if let Some(id) = id_opt {
            self.element_by_id.insert_str(id, element);
        }
    }

    pub fn unregister_id(&mut self, id: &str) {
        self.element_by_id.shift_remove(id);
    }

    // ------------------------------------------------------------------
    // KYVELIX-W459A: epoch-invalidated scan indexes / collections.
    // ------------------------------------------------------------------

    /// Pre-order element walk over `root`'s subtree (inclusive), document
    /// order. Used to build the lazy indexes.
    fn walk_elements_preorder<F: FnMut(NodeId)>(&self, root: NodeId, mut f: F) {
        if !self.arena.is_live(root) {
            return;
        }
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if self.arena.node_type(id) == Some(crate::soa::NodeType::Element) {
                f(id);
            }
            if let Some(children) = self.children(id) {
                stack.extend(children.iter().rev().copied());
            }
        }
    }

    fn build_tag_index(
        &self,
    ) -> (
        std::collections::HashMap<Box<str>, Vec<NodeId>>,
        Vec<NodeId>,
        Vec<u32>,
    ) {
        let mut map: std::collections::HashMap<Box<str>, Vec<NodeId>> =
            std::collections::HashMap::new();
        let mut all = Vec::new();
        let mut rank = vec![u32::MAX; self.arena.len()];
        if let Some(root) = self.document_element() {
            self.walk_elements_preorder(root, |id| {
                rank[id.0 as usize] = all.len() as u32;
                all.push(id);
                if let Some(tag) = self.node(id).and_then(|n| n.tag_name()) {
                    let lower;
                    let key: &str = if tag.bytes().any(|b| b.is_ascii_uppercase()) {
                        lower = tag.to_ascii_lowercase();
                        &lower
                    } else {
                        tag
                    };
                    if let Some(v) = map.get_mut(key) {
                        v.push(id);
                    } else {
                        map.insert(key.into(), vec![id]);
                    }
                }
            });
        }
        all.shrink_to_fit();
        for v in map.values_mut() {
            v.shrink_to_fit();
        }
        (map, all, rank)
    }

    fn build_class_index(
        &self,
    ) -> (
        std::collections::HashMap<Box<str>, Vec<NodeId>>,
        Vec<NodeId>,
        Vec<u32>,
    ) {
        let mut map: std::collections::HashMap<Box<str>, Vec<NodeId>> =
            std::collections::HashMap::new();
        let mut all = Vec::new();
        let mut rank = vec![u32::MAX; self.arena.len()];
        if let Some(root) = self.document_element() {
            self.walk_elements_preorder(root, |id| {
                rank[id.0 as usize] = all.len() as u32;
                all.push(id);
                if let Some(cls) = self.node(id).and_then(|n| n.get_attr("class")) {
                    for tok in cls.split_whitespace() {
                        if let Some(v) = map.get_mut(tok) {
                            if v.last() != Some(&id) {
                                v.push(id);
                            }
                        } else {
                            map.insert(tok.into(), vec![id]);
                        }
                    }
                }
            });
        }
        for v in map.values_mut() {
            v.shrink_to_fit();
        }
        (map, all, rank)
    }

    fn build_name_index(
        &self,
    ) -> (
        std::collections::HashMap<Box<str>, Vec<NodeId>>,
        Vec<NodeId>,
        Vec<u32>,
    ) {
        let mut map: std::collections::HashMap<Box<str>, Vec<NodeId>> =
            std::collections::HashMap::new();
        let mut all = Vec::new();
        let mut rank = vec![u32::MAX; self.arena.len()];
        if let Some(root) = self.document_element() {
            self.walk_elements_preorder(root, |id| {
                rank[id.0 as usize] = all.len() as u32;
                all.push(id);
                if let Some(name) = self.node(id).and_then(|n| n.get_attr("name")) {
                    if let Some(v) = map.get_mut(name) {
                        v.push(id);
                    } else {
                        map.insert(name.into(), vec![id]);
                    }
                }
            });
        }
        for v in map.values_mut() {
            v.shrink_to_fit();
        }
        (map, all, rank)
    }

    fn build_id_index(
        &self,
    ) -> (
        std::collections::HashMap<Box<str>, Vec<NodeId>>,
        Vec<NodeId>,
        Vec<u32>,
    ) {
        let mut map: std::collections::HashMap<Box<str>, Vec<NodeId>> =
            std::collections::HashMap::new();
        let mut all = Vec::new();
        let mut rank = vec![u32::MAX; self.arena.len()];
        if let Some(root) = self.document_element() {
            self.walk_elements_preorder(root, |id| {
                rank[id.0 as usize] = all.len() as u32;
                all.push(id);
                if let Some(idv) = self.node(id).and_then(|n| n.get_attr("id")) {
                    if let Some(v) = map.get_mut(idv) {
                        v.push(id);
                    } else {
                        map.insert(idv.into(), vec![id]);
                    }
                }
            });
        }
        for v in map.values_mut() {
            v.shrink_to_fit();
        }
        (map, all, rank)
    }

    /// Snapshot of all elements with tag `tag` in document order (ASCII
    /// case-insensitive, matching `Selector::Tag`; `*` = all elements).
    /// Backed by the lazy tag index; invalidated by `mutation_epoch`.
    pub fn get_elements_by_tag_name(&self, tag: &str) -> Vec<NodeId> {
        let mut out = Vec::new();
        self.get_elements_by_tag_name_into(tag, &mut out);
        out
    }

    pub fn get_elements_by_tag_name_into(&self, tag: &str, out: &mut Vec<NodeId>) -> usize {
        out.clear();
        let mut cache = self
            .scan_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.ensure_epoch(self.mutation_epoch, self.arena.mutation_seq(), crate::element::element_mutation_seq());
        if cache.tag_index.is_none() {
            let (map, all, rank) = self.build_tag_index();
            cache.tag_index = Some(map);
            cache.apply_order(all, rank);
            cache.builds += 1;
        }
        if tag == "*" {
            out.extend_from_slice(&cache.all_elements);
        } else if !tag.is_empty() {
            let lower;
            let key: &str = if tag.bytes().any(|b| b.is_ascii_uppercase()) {
                lower = tag.to_ascii_lowercase();
                &lower
            } else {
                tag
            };
            if let Some(v) = cache.tag_index.as_ref().and_then(|m| m.get(key)) {
                out.extend_from_slice(v);
            }
        }
        out.len()
    }

    /// Snapshot of elements whose class list contains every whitespace-
    /// separated token in `class_names` (document order). Empty argument
    /// returns empty (matching `getElementsByClassName`).
    pub fn get_elements_by_class_name(&self, class_names: &str) -> Vec<NodeId> {
        let mut out = Vec::new();
        self.get_elements_by_class_name_into(class_names, &mut out);
        out
    }

    pub fn get_elements_by_class_name_into(
        &self,
        class_names: &str,
        out: &mut Vec<NodeId>,
    ) -> usize {
        out.clear();
        let tokens: Vec<&str> = class_names.split_whitespace().collect();
        if tokens.is_empty() {
            return 0;
        }
        let mut cache = self
            .scan_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.ensure_epoch(self.mutation_epoch, self.arena.mutation_seq(), crate::element::element_mutation_seq());
        if cache.class_index.is_none() {
            let (map, all, rank) = self.build_class_index();
            cache.class_index = Some(map);
            cache.apply_order(all, rank);
            cache.builds += 1;
        }
        let map = cache.class_index.as_ref().unwrap();
        if tokens.len() == 1 {
            if let Some(v) = map.get(tokens[0]) {
                out.extend_from_slice(v);
            }
        } else {
            let mut best: Option<&Vec<NodeId>> = None;
            for t in &tokens {
                match map.get(*t) {
                    Some(v) => {
                        if best.map_or(true, |b| v.len() < b.len()) {
                            best = Some(v);
                        }
                    }
                    None => return 0,
                }
            }
            if let Some(cands) = best {
                for &id in cands {
                    if let Some(node) = self.node(id) {
                        if tokens.iter().all(|t| node.has_class(t)) {
                            out.push(id);
                        }
                    }
                }
            }
        }
        out.len()
    }

    /// Snapshot of elements with `name` attribute equal to `name` (exact,
    /// document order). Backed by the lazy name index.
    pub fn get_elements_by_name(&self, name: &str) -> Vec<NodeId> {
        let mut out = Vec::new();
        self.get_elements_by_name_into(name, &mut out);
        out
    }

    pub fn get_elements_by_name_into(&self, name: &str, out: &mut Vec<NodeId>) -> usize {
        out.clear();
        let mut cache = self
            .scan_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.ensure_epoch(self.mutation_epoch, self.arena.mutation_seq(), crate::element::element_mutation_seq());
        if cache.name_index.is_none() {
            let (map, all, rank) = self.build_name_index();
            cache.name_index = Some(map);
            cache.apply_order(all, rank);
            cache.builds += 1;
        }
        if let Some(v) = cache.name_index.as_ref().and_then(|m| m.get(name)) {
            out.extend_from_slice(v);
        }
        out.len()
    }

    /// Snapshot of all elements with `id` attribute equal to `id` (document
    /// order; unlike `get_element_by_id`, returns duplicates too). Empty id
    /// returns empty.
    pub fn get_elements_by_id(&self, id: &str) -> Vec<NodeId> {
        let mut out = Vec::new();
        self.get_elements_by_id_into(id, &mut out);
        out
    }

    pub fn get_elements_by_id_into(&self, id: &str, out: &mut Vec<NodeId>) -> usize {
        out.clear();
        if id.is_empty() {
            return 0;
        }
        let mut cache = self
            .scan_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.ensure_epoch(self.mutation_epoch, self.arena.mutation_seq(), crate::element::element_mutation_seq());
        if cache.id_index.is_none() {
            let (map, all, rank) = self.build_id_index();
            cache.id_index = Some(map);
            cache.apply_order(all, rank);
            cache.builds += 1;
        }
        if let Some(v) = cache.id_index.as_ref().and_then(|m| m.get(id)) {
            out.extend_from_slice(v);
        }
        out.len()
    }

    fn walk_attr_values(
        &self,
        root: NodeId,
        name: &str,
        results: &mut Vec<(NodeId, String)>,
    ) {
        if !self.arena.is_live(root) {
            return;
        }
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if self.arena.node_type(id) == Some(crate::soa::NodeType::Element) {
                if let Some(val) = self.node(id).and_then(|n| n.get_attr(name)) {
                    results.push((id, val.to_string()));
                }
            }
            if let Some(children) = self.children(id) {
                stack.extend(children.iter().rev().copied());
            }
        }
    }

    /// Bulk attribute scan: collect `(node, value)` for every element in
    /// `root`'s subtree (inclusive) carrying attribute `name`, in document
    /// order. Uncached; reuses the caller-owned `out` entries' String
    /// capacities across calls (no per-value allocation after warmup). Use
    /// `attr_scan_cached` for repeated scans of the same `(root, name)`.
    pub fn collect_attr_values_into(
        &self,
        root: NodeId,
        name: &str,
        out: &mut Vec<(NodeId, String)>,
    ) -> usize {
        if !self.arena.is_live(root) {
            out.clear();
            return 0;
        }
        let mut n = 0usize;
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if self.arena.node_type(id) == Some(crate::soa::NodeType::Element) {
                if let Some(val) = self.node(id).and_then(|n| n.get_attr(name)) {
                    if n < out.len() {
                        out[n].0 = id;
                        out[n].1.clear();
                        out[n].1.push_str(val);
                    } else {
                        out.push((id, val.to_string()));
                    }
                    n += 1;
                }
            }
            if let Some(children) = self.children(id) {
                stack.extend(children.iter().rev().copied());
            }
        }
        out.truncate(n);
        n
    }

    /// Cached bulk attribute scan: returns a shared `Arc` result list for
    /// `(root, name)`, rebuilt lazily when `mutation_epoch` changes. Repeated
    /// callers share the values without cloning every string.
    pub fn attr_scan_cached(
        &self,
        root: NodeId,
        name: &str,
    ) -> std::sync::Arc<Vec<(NodeId, String)>> {
        if !self.arena.is_live(root) {
            return std::sync::Arc::new(Vec::new());
        }
        let mut cache = self
            .scan_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.ensure_epoch(self.mutation_epoch, self.arena.mutation_seq(), crate::element::element_mutation_seq());
        let key = (root, name.to_string());
        if let Some(v) = cache.attr_scan_cache.get(&key) {
            let out = std::sync::Arc::clone(v);
            cache.hits += 1;
            return out;
        }
        cache.misses += 1;
        let mut results: Vec<(NodeId, String)> = Vec::new();
        self.walk_attr_values(root, name, &mut results);
        results.shrink_to_fit();
        let bytes: usize = results
            .iter()
            .map(|(_, s)| s.capacity() + std::mem::size_of::<(NodeId, String)>())
            .sum();
        let arc = std::sync::Arc::new(results);
        if cache.attr_scan_cache.len() < ATTR_SCAN_CACHE_CAP
            && cache.attr_scan_cache_bytes + bytes <= ATTR_SCAN_CACHE_MAX_BYTES
        {
            cache.attr_scan_cache_bytes += bytes;
            cache.attr_scan_cache.insert(key, std::sync::Arc::clone(&arc));
        }
        arc
    }

    /// Cached text content (all text nodes) for `id`; epoch-invalidated.
    pub fn text_content_cached(&self, id: NodeId) -> String {
        let mut s = String::new();
        self.text_content_into_cached(id, &mut s);
        s
    }

    pub fn text_content_into_cached(&self, id: NodeId, result: &mut String) {
        result.clear();
        let mut cache = self
            .scan_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.ensure_epoch(self.mutation_epoch, self.arena.mutation_seq(), crate::element::element_mutation_seq());
        let key = (id, false);
        if let Some((v, _)) = cache.text_cache.get(&key) {
            result.push_str(v);
            cache.hits += 1;
            return;
        }
        cache.misses += 1;
        let mut s = String::new();
        self.text_content_into(id, &mut s);
        s.shrink_to_fit();
        if cache.text_cache.len() < TEXT_CACHE_CAP
            && cache.text_cache_bytes + s.capacity() <= TEXT_CACHE_MAX_BYTES
        {
            cache.text_cache_bytes += s.capacity();
            cache.text_cache.insert(key, (s.clone(), 0));
        }
        result.push_str(&s);
    }

    /// Cached inline-visible text (same rules as `collect_text_into`);
    /// returns the number of text nodes appended.
    pub fn collect_text_into_cached(&self, id: NodeId, out: &mut String) -> usize {
        out.clear();
        let mut cache = self
            .scan_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.ensure_epoch(self.mutation_epoch, self.arena.mutation_seq(), crate::element::element_mutation_seq());
        let key = (id, true);
        if let Some((v, count)) = cache.text_cache.get(&key) {
            out.push_str(v);
            let count = *count;
            cache.hits += 1;
            return count;
        }
        cache.misses += 1;
        let mut s = String::new();
        let count = self.collect_text_into(id, &mut s);
        s.shrink_to_fit();
        if cache.text_cache.len() < TEXT_CACHE_CAP
            && cache.text_cache_bytes + s.capacity() <= TEXT_CACHE_MAX_BYTES
        {
            cache.text_cache_bytes += s.capacity();
            cache.text_cache.insert(key, (s.clone(), count));
        }
        out.push_str(&s);
        count
    }

    /// Shared cached text helper for the payload bridge.
    pub(crate) fn cached_text_string(&self, id: NodeId, visible_only: bool) -> String {
        let mut cache = self
            .scan_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.ensure_epoch(self.mutation_epoch, self.arena.mutation_seq(), crate::element::element_mutation_seq());
        let key = (id, visible_only);
        if let Some((v, _)) = cache.text_cache.get(&key) {
            let s = v.clone();
            cache.hits += 1;
            return s;
        }
        cache.misses += 1;
        let mut s = String::new();
        let count = if visible_only {
            self.collect_text_into(id, &mut s)
        } else {
            self.text_content_into(id, &mut s);
            0
        };
        s.shrink_to_fit();
        if cache.text_cache.len() < TEXT_CACHE_CAP
            && cache.text_cache_bytes + s.capacity() <= TEXT_CACHE_MAX_BYTES
        {
            cache.text_cache_bytes += s.capacity();
            cache.text_cache.insert(key, (s.clone(), count));
        }
        s
    }

    /// Diagnostics snapshot of the scan cache (indexes, entries, bytes,
    /// hit/miss/build/invalidation counters).
    pub fn scan_cache_stats(&self) -> ScanCacheStats {
        let cache = self
            .scan_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.stats()
    }

    /// Drop all cached scan data (indexes, selector/text/attr caches).
    pub fn scan_cache_clear(&self) {
        let mut cache = self
            .scan_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.clear_data();
    }

    pub fn text_content(&self, id: NodeId) -> String {
        let mut result = String::new();
        self.text_content_into(id, &mut result);
        result
    }

    /// KYVELIX-W400A: append the subtree's text into a caller-owned buffer
    /// (reusable across calls). The walk stack lives inline for shallow
    /// trees instead of allocating a `Vec` per call.
    pub fn text_content_into(&self, id: NodeId, result: &mut String) {
        // KYVELIX-W82A: iterative pre-order walk with an explicit stack —
        // the old recursive `collect_text` SIGSEGV'd the host on deeply
        // nested documents (creepjs-replica class crash: a 200k-deep tree
        // overflowed the 2 MiB tokio worker stack).
        let mut stack: SmallVec<[NodeId; 128]> = SmallVec::new();
        stack.push(id);
        while let Some(cur) = stack.pop() {
            if let Some(node) = self.node(cur) {
                if let Some(text) = node.data.as_text() {
                    result.push_str(text);
                }
                if let Some(children) = self.children(cur) {
                    stack.extend(children.iter().rev().copied());
                }
            }
        }
    }

    pub fn inner_html(&self, id: NodeId) -> String {
        let mut out = String::new();
        self.inner_html_into(id, &mut out);
        out
    }

    /// KYVELIX-W400A: serialize children into a reusable buffer.
    pub fn inner_html_into(&self, id: NodeId, out: &mut String) {
        for &child in self.children(id).unwrap_or(&[]) {
            self.serialize_node(child, out);
        }
    }

    pub fn outer_html(&self, id: NodeId) -> String {
        let mut out = String::new();
        self.outer_html_into(id, &mut out);
        out
    }

    pub fn outer_html_into(&self, id: NodeId, out: &mut String) {
        self.serialize_node(id, out);
    }

    fn serialize_node(&self, id: NodeId, out: &mut String) {
        // KYVELIX-W82A: iterative with an explicit work stack — the old
        // recursive version SIGSEGV'd on deeply nested documents (a 200k-deep
        // tree overflowed the 2 MiB tokio worker stack; creepjs-replica class
        // crash). `Close` entries emit the matching end tag after the element's
        // children have been serialized.
        //
        // KYVELIX-W400A: `Close` carries the NodeId and re-reads the tag name
        // at close time instead of cloning every tag String onto the stack
        // (one allocation per serialized element).
        #[derive(Clone, Copy)]
        enum Work {
            Node(NodeId),
            Close(NodeId),
        }
        let mut stack: SmallVec<[Work; 32]> = SmallVec::new();
        stack.push(Work::Node(id));
        while let Some(work) = stack.pop() {
            match work {
                Work::Close(node_id) => {
                    out.push_str("</");
                    if let Some(tag) = self.node(node_id).and_then(|n| n.tag_name()) {
                        out.push_str(tag);
                    }
                    out.push('>');
                }
                Work::Node(cur) => {
                    let Some(node) = self.node(cur) else { continue };
                    match &node.data {
                        NodeData::Element(elem) => {
                            out.push('<');
                            out.push_str(&elem.tag_name);
                            for attr in &elem.attrs {
                                out.push(' ');
                                out.push_str(&attr.name);
                                out.push_str("=\"");
                                escape_attr(&attr.value, out);
                                out.push('"');
                            }
                            out.push('>');
                            if !VOID_ELEMENTS.contains(&elem.tag_name.as_str()) {
                                stack.push(Work::Close(cur));
                                if let Some(children) = self.children(cur) {
                                    stack.extend(children.iter().rev().copied().map(Work::Node));
                                }
                            }
                        }
                        NodeData::Text(t) => escape_text(t, out),
                        NodeData::Comment(c) => {
                            out.push_str("<!--");
                            out.push_str(c);
                            out.push_str("-->");
                        }
                        NodeData::Doctype { name, public_id, system_id } => {
                            out.push_str("<!DOCTYPE ");
                            out.push_str(name);
                            if !public_id.is_empty() {
                                out.push_str(" PUBLIC \"");
                                out.push_str(public_id);
                                out.push('"');
                                if !system_id.is_empty() {
                                    out.push_str(" \"");
                                    out.push_str(system_id);
                                    out.push('"');
                                }
                            } else if !system_id.is_empty() {
                                out.push_str(" SYSTEM \"");
                                out.push_str(system_id);
                                out.push('"');
                            }
                            out.push('>');
                        }
                        NodeData::DocumentFragment => {
                            if let Some(children) = self.children(cur) {
                                stack.extend(children.iter().rev().copied().map(Work::Node));
                            }
                        }
                        NodeData::ProcessingInstruction { target, data } => {
                            // The html5lib reference serializer always
                            // separates target and data with a single space,
                            // even when the data section is empty — the WPT
                            // processing-instructions.dat corpus expects
                            // `<?something ?>` for `<?something>`.
                            out.push_str("<?");
                            out.push_str(target);
                            out.push(' ');
                            out.push_str(data);
                            out.push_str("?>");
                        }
                    }
                }
            }
        }
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn set_title(&mut self, title: &str) {
        self.title = title.to_string();
    }

    /// KYVELIX-W421A: next node in pre-order within `root`'s subtree
    /// (document order), zero allocation. Used by the visitor selectors.
    pub(crate) fn next_preorder_within(&self, id: NodeId, root: NodeId) -> Option<NodeId> {
        if let Some(child) = self.first_child(id) {
            return Some(child);
        }
        let mut cur = id;
        while cur != root {
            if let Some(sib) = self.next_sibling(cur) {
                return Some(sib);
            }
            cur = self.parent(cur)?;
        }
        None
    }

    /// KYVELIX-W459A: extract a candidate-narrowing hint from a parsed
    /// selector (rightmost compound; priority Id > Class > Tag > All).
    fn selector_hint<'a>(sel: &'a Selector) -> Option<Hint<'a>> {
        fn rank(h: &Hint) -> u8 {
            match h {
                Hint::Id(_) => 3,
                Hint::Class(_) => 2,
                Hint::Tag(_) => 1,
                Hint::All => 0,
            }
        }
        match sel {
            Selector::Universal => Some(Hint::All),
            Selector::Tag(name) => Some(Hint::Tag(name.as_str())),
            Selector::Class(name) => Some(Hint::Class(name.as_str())),
            Selector::Id(name) => Some(Hint::Id(name.as_str())),
            Selector::Compound(parts) => {
                let mut best: Option<Hint<'a>> = None;
                for p in parts {
                    if let Some(h) = Self::selector_hint(p) {
                        if best.map_or(true, |b| rank(&h) > rank(&b)) {
                            best = Some(h);
                        }
                    }
                }
                best
            }
            Selector::Complex { right, .. } => Self::selector_hint(right),
            _ => None,
        }
    }

    /// Ensure the index required by `hint` is built and return its candidate
    /// list in document order. `None` means the index has no entry for the
    /// requested key (zero candidates).
    fn candidates_for_hint<'a>(
        &self,
        cache: &'a mut ScanCache,
        hint: Hint,
    ) -> Option<&'a [NodeId]> {
        match hint {
            Hint::All => {
                if !cache.order_valid {
                    let (map, all, rank) = self.build_tag_index();
                    cache.tag_index = Some(map);
                    cache.apply_order(all, rank);
                    cache.builds += 1;
                }
                Some(cache.all_elements.as_slice())
            }
            Hint::Tag(name) => {
                if cache.tag_index.is_none() {
                    let (map, all, rank) = self.build_tag_index();
                    cache.tag_index = Some(map);
                    cache.apply_order(all, rank);
                    cache.builds += 1;
                }
                let lower;
                let key: &str = if name.bytes().any(|b| b.is_ascii_uppercase()) {
                    lower = name.to_ascii_lowercase();
                    &lower
                } else {
                    name
                };
                cache
                    .tag_index
                    .as_ref()
                    .and_then(|m| m.get(key))
                    .map(|v| v.as_slice())
            }
            Hint::Class(name) => {
                if cache.class_index.is_none() {
                    let (map, all, rank) = self.build_class_index();
                    cache.class_index = Some(map);
                    cache.apply_order(all, rank);
                    cache.builds += 1;
                }
                cache
                    .class_index
                    .as_ref()
                    .and_then(|m| m.get(name))
                    .map(|v| v.as_slice())
            }
            Hint::Id(name) => {
                if cache.id_index.is_none() {
                    let (map, all, rank) = self.build_id_index();
                    cache.id_index = Some(map);
                    cache.apply_order(all, rank);
                    cache.builds += 1;
                }
                cache
                    .id_index
                    .as_ref()
                    .and_then(|m| m.get(name))
                    .map(|v| v.as_slice())
            }
        }
    }

    /// Full pre-order walk collecting matches (used when no index hint
    /// applies or for root-scoped queries on non-document roots).
    fn walk_matches(
        &self,
        root: NodeId,
        exclude_root: bool,
        selectors: &[Selector],
        results: &mut Vec<NodeId>,
    ) {
        if !self.arena.is_live(root) {
            return;
        }
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if !(exclude_root && id == root)
                && self.arena.node_type(id) == Some(crate::soa::NodeType::Element)
                && selectors.iter().any(|s| s.matches(self, id))
            {
                results.push(id);
            }
            if let Some(children) = self.children(id) {
                stack.extend(children.iter().rev().copied());
            }
        }
    }

    fn first_match_walk(
        &self,
        root: NodeId,
        exclude_root: bool,
        selectors: &[Selector],
    ) -> Option<NodeId> {
        if !self.arena.is_live(root) {
            return None;
        }
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if !(exclude_root && id == root)
                && self.arena.node_type(id) == Some(crate::soa::NodeType::Element)
                && selectors.iter().any(|s| s.matches(self, id))
            {
                return Some(id);
            }
            if let Some(children) = self.children(id) {
                stack.extend(children.iter().rev().copied());
            }
        }
        None
    }

    /// KYVELIX-W503A: parse `selector` once and cache the parsed group
    /// (parse-only data, survives epoch invalidation; cleared on navigation
    /// or capacity overflow). Invalid selectors are not cached.
    pub(crate) fn parse_selector_cached(
        &self,
        selector: &str,
    ) -> Result<Arc<[Selector]>, SelectorError> {
        {
            let cache = self
                .scan_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(parsed) = cache.parsed_selectors.get(selector) {
                return Ok(parsed.clone());
            }
        }
        let parsed: Arc<[Selector]> = parse_selector_group(selector)?.into();
        let mut cache = self
            .scan_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if cache.parsed_selectors.len() >= PARSED_SELECTOR_CACHE_CAP {
            cache.parsed_selectors.clear();
        }
        cache.parsed_selectors.insert(selector.into(), parsed.clone());
        Ok(parsed)
    }

    /// Cached selector result list for `(root, exclude_root, selector)`.
    /// Document-level queries share `selector_cache`; root-scoped queries use
    /// `root_selector_cache`. Returns a shared `Arc<[NodeId]>` so cache hits
    /// do not clone the result Vec. The cache lock is released before
    /// returning.
    pub(crate) fn selector_results_cached(
        &self,
        root: NodeId,
        exclude_root: bool,
        selector: &str,
        selectors: &[Selector],
    ) -> Arc<[NodeId]> {
        let doc_level = Some(root) == self.document_element() && !exclude_root;
        let mut cache = self
            .scan_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.ensure_epoch(self.mutation_epoch, self.arena.mutation_seq(), crate::element::element_mutation_seq());
        if doc_level {
            if let Some(v) = cache.selector_cache.get(selector) {
                let out = v.clone();
                cache.hits += 1;
                return out;
            }
            cache.misses += 1;
        } else {
            if let Some(v) = cache
                .root_selector_cache
                .get(&(root, exclude_root))
                .and_then(|m| m.get(selector))
            {
                let out = v.clone();
                cache.hits += 1;
                return out;
            }
            cache.misses += 1;
        }
        let hint = if selectors.len() == 1 {
            Self::selector_hint(&selectors[0])
        } else {
            None
        };
        let mut results = Vec::new();
        if doc_level {
            if let Some(h) = hint {
                if let Some(cands) = self.candidates_for_hint(&mut cache, h) {
                    for &id in cands {
                        if selectors.iter().any(|s| s.matches(self, id)) {
                            results.push(id);
                        }
                    }
                }
            } else {
                self.walk_matches(root, false, selectors, &mut results);
            }
            if cache.selector_cache.len() >= SELECTOR_CACHE_CAP {
                cache.selector_cache.clear();
            }
            results.shrink_to_fit();
            let arc: Arc<[NodeId]> = results.into();
            cache.selector_cache.insert(selector.into(), arc.clone());
            cache.builds += 1;
            arc
        } else {
            self.walk_matches(root, exclude_root, selectors, &mut results);
            results.shrink_to_fit();
            let total: usize = cache.root_selector_cache.values().map(|m| m.len()).sum();
            if total >= ROOT_SELECTOR_CACHE_CAP {
                cache.root_selector_cache.clear();
            }
            let arc: Arc<[NodeId]> = results.into();
            cache
                .root_selector_cache
                .entry((root, exclude_root))
                .or_default()
                .insert(selector.into(), arc.clone());
            cache.builds += 1;
            arc
        }
    }

    /// Cached first match for `(root, exclude_root, selector)`.
    pub(crate) fn first_match_cached(
        &self,
        root: NodeId,
        exclude_root: bool,
        selector: &str,
        selectors: &[Selector],
    ) -> Option<NodeId> {
        let doc_level = Some(root) == self.document_element() && !exclude_root;
        let mut cache = self
            .scan_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.ensure_epoch(self.mutation_epoch, self.arena.mutation_seq(), crate::element::element_mutation_seq());
        if let Some(v) = cache
            .first_cache
            .get(&(root, exclude_root))
            .and_then(|m| m.get(selector))
        {
            let out = *v;
            cache.hits += 1;
            return out;
        }
        cache.misses += 1;
        let hint = if selectors.len() == 1 {
            Self::selector_hint(&selectors[0])
        } else {
            None
        };
        let found = if doc_level {
            if let Some(h) = hint {
                let mut found = None;
                if let Some(cands) = self.candidates_for_hint(&mut cache, h) {
                    for &id in cands {
                        if selectors.iter().any(|s| s.matches(self, id)) {
                            found = Some(id);
                            break;
                        }
                    }
                }
                found
            } else {
                self.first_match_walk(root, false, selectors)
            }
        } else {
            self.first_match_walk(root, exclude_root, selectors)
        };
        let total: usize = cache.first_cache.values().map(|m| m.len()).sum();
        if total >= FIRST_CACHE_CAP {
            cache.first_cache.clear();
        }
        cache
            .first_cache
            .entry((root, exclude_root))
            .or_default()
            .insert(selector.into(), found);
        cache.builds += 1;
        found
    }

    /// KYVELIX-W459A: first match in document order (cached per epoch).
    pub fn query_selector(&self, selector: &str) -> Result<Option<NodeId>, SelectorError> {
        let selectors = self.parse_selector_cached(selector)?;
        let Some(root) = self.document_element() else {
            return Ok(None);
        };
        Ok(self.first_match_cached(root, false, selector, &selectors))
    }

    /// KYVELIX-W421A: selector visitor over the document element subtree
    /// (inclusive, same order/semantics as `query_selector_all`). Results are
    /// served from the epoch-invalidated selector cache; the visitor runs
    /// after the cache lock is released.
    pub fn select_all_with<F: FnMut(NodeId)>(
        &self,
        selector: &str,
        mut visitor: F,
    ) -> Result<usize, SelectorError> {
        let selectors = self.parse_selector_cached(selector)?;
        let Some(root) = self.document_element() else {
            return Ok(0);
        };
        let results = self.selector_results_cached(root, false, selector, &selectors);
        let n = results.len();
        for &id in results.iter() {
            visitor(id);
        }
        Ok(n)
    }

    /// KYVELIX-W421A: like `select_all_with` but appends matches into a
    /// caller-owned Vec (reusable across calls).
    pub fn select_all_into(
        &self,
        selector: &str,
        out: &mut Vec<NodeId>,
    ) -> Result<usize, SelectorError> {
        let selectors = self.parse_selector_cached(selector)?;
        let Some(root) = self.document_element() else {
            return Ok(0);
        };
        let results = self.selector_results_cached(root, false, selector, &selectors);
        out.extend_from_slice(&results);
        Ok(results.len())
    }

    /// KYVELIX-W421A: visitor selector rooted at any live node (detached
    /// fragments/elements supported), including `root` itself if it matches.
    pub fn select_all_with_root<F: FnMut(NodeId)>(
        &self,
        root: NodeId,
        selector: &str,
        mut visitor: F,
    ) -> Result<usize, SelectorError> {
        let selectors = self.parse_selector_cached(selector)?;
        if !self.arena.is_live(root) {
            return Ok(0);
        }
        let results = self.selector_results_cached(root, false, selector, &selectors);
        let n = results.len();
        for &id in results.iter() {
            visitor(id);
        }
        Ok(n)
    }

    /// KYVELIX-W421A: visitor selector over `root`'s descendants (excluding
    /// `root` itself — `Element.querySelectorAll` semantics).
    pub fn select_descendants_with<F: FnMut(NodeId)>(
        &self,
        root: NodeId,
        selector: &str,
        mut visitor: F,
    ) -> Result<usize, SelectorError> {
        let selectors = self.parse_selector_cached(selector)?;
        if !self.arena.is_live(root) {
            return Ok(0);
        }
        let results = self.selector_results_cached(root, true, selector, &selectors);
        let n = results.len();
        for &id in results.iter() {
            visitor(id);
        }
        Ok(n)
    }

    /// KYVELIX-W520A: first descendant match (excluding `root` itself),
    /// cached per epoch. Early-exits on the first match instead of building
    /// the full descendant result list.
    pub fn query_selector_in(
        &self,
        root: NodeId,
        selector: &str,
    ) -> Result<Option<NodeId>, SelectorError> {
        let selectors = self.parse_selector_cached(selector)?;
        if !self.arena.is_live(root) {
            return Ok(None);
        }
        Ok(self.first_match_cached(root, true, selector, &selectors))
    }

    pub fn query_selector_all(&self, selector: &str) -> Result<Vec<NodeId>, SelectorError> {
        let selectors = self.parse_selector_cached(selector)?;
        let Some(root) = self.document_element() else {
            return Ok(Vec::new());
        };
        Ok(self
            .selector_results_cached(root, false, selector, &selectors)
            .to_vec())
    }

    pub fn add_event_listener(&mut self, target: NodeId, event_type: &str, listener: Box<dyn Fn(&Event) + Send + Sync>) {
        self.event_dispatcher.add_listener(target, event_type, listener);
    }

    pub fn add_event_listener_with_options(&mut self, target: NodeId, event_type: &str, listener: Box<dyn Fn(&Event) + Send + Sync>, capture: bool) {
        self.event_dispatcher.add_listener_with_options(target, event_type, listener, capture);
    }

    pub fn remove_event_listener(&mut self, target: NodeId, event_type: &str) {
        self.event_dispatcher.remove_listener(target, event_type);
    }

    pub fn dispatch_event(&mut self, target: NodeId, event: Event) -> bool {
        let path = self.build_propagation_path(target);
        crate::events::dispatch_with_path(&mut self.event_dispatcher, &path, target, event)
    }

    fn build_propagation_path(&self, target: NodeId) -> Vec<NodeId> {
        let mut path = Vec::new();
        let mut current = Some(target);
        while let Some(node) = current {
            path.push(node);
            current = self.parent(node);
        }
        path
    }

    pub fn is_connected(&self, id: NodeId) -> bool {
        // KYVELIX-W520A: the document element is connected to the document
        // even when built programmatically (parser fast paths set the flag
        // on descendants but the html root is only pushed to
        // document_children). Treating it as connected also lets
        // append_child/insert_before propagate CONNECTED into hand-built
        // trees.
        self.arena.flags(id).contains(NodeFlags::CONNECTED)
            || (self.document_element_hint == Some(id) && self.arena.is_live(id))
    }

    pub fn create_range(&self) -> Range {
        Range::new(self)
    }

    pub fn get_selection(&self) -> &Selection {
        &self.selection
    }

    pub fn create_shadow_root(&mut self, host: NodeId, mode: ShadowMode) -> Result<NodeId, DomError> {
        let _root = ShadowRoot::new(host, mode);
        let id = self.allocate_node(Node::new(NodeData::Element(
            ElementData::from_tag_name("shadow-root".to_string()),
        )));
        Ok(id)
    }
}

fn escape_attr(s: &str, out: &mut String) {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
}

fn escape_text(s: &str, out: &mut String) {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
}

const VOID_ELEMENTS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input",
    "link", "meta", "param", "source", "track", "wbr",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomError {
    NotFound,
    HierarchyRequest,
    InvalidState,
}

impl std::fmt::Display for DomError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DomError::NotFound => f.write_str("Node not found"),
            DomError::HierarchyRequest => f.write_str("Hierarchy request error"),
            DomError::InvalidState => f.write_str("Invalid state"),
        }
    }
}

impl std::error::Error for DomError {}

/// KYVELIX-W111A: attribute-selector operator (`[a op b]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttrOp {
    /// `[a]` — presence.
    Exists,
    /// `[a=b]`.
    Equals,
    /// `[a~=b]` — whitespace-separated token.
    Includes,
    /// `[a|=b]` — exact, or `b` followed by `-`.
    DashMatch,
    /// `[a^=b]`.
    Prefix,
    /// `[a$=b]`.
    Suffix,
    /// `[a*=b]`.
    Substring,
}

/// KYVELIX-W111A: one attribute selector, e.g. `[href^="https" i]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttrSel {
    name: String,
    op: AttrOp,
    value: String,
    /// The `i` / `s` case-sensitivity flag.
    case_insensitive: bool,
}

/// KYVELIX-W111A: `An+B` microsyntax (also `odd`, `even`, and bare `n`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nth {
    a: i32,
    b: i32,
}

impl Nth {
    fn parse(s: &str) -> Option<Nth> {
        // KYVELIX-W400A: normalise into one inline buffer (lowercase + strip
        // ASCII whitespace) instead of allocating two Strings per call.
        let mut buf: SmallVec<[u8; 32]> = SmallVec::new();
        for c in s.trim().bytes() {
            if !c.is_ascii_whitespace() {
                buf.push(c.to_ascii_lowercase());
            }
        }
        let compact = std::str::from_utf8(&buf).ok()?;
        if compact.is_empty() {
            return None;
        }
        if compact == "odd" {
            return Some(Nth { a: 2, b: 1 });
        }
        if compact == "even" {
            return Some(Nth { a: 2, b: 0 });
        }
        if let Some(idx) = compact.find('n') {
            let (a_part, b_part) = compact.split_at(idx);
            let b_part = &b_part[1..]; // skip 'n'
            let a = match a_part {
                "" | "+" => 1,
                "-" => -1,
                other => other.parse::<i32>().ok()?,
            };
            let b = if b_part.is_empty() {
                0
            } else {
                b_part.parse::<i32>().ok()?
            };
            Some(Nth { a, b })
        } else {
            // No `n`: a plain integer is `0n+b`.
            compact.parse::<i32>().ok().map(|b| Nth { a: 0, b })
        }
    }

    /// True when `index` (1-based) satisfies `an+b`.
    fn matches(self, index: usize) -> bool {
        if self.a == 0 {
            return index as i32 == self.b;
        }
        let diff = index as i32 - self.b;
        diff % self.a == 0 && diff / self.a >= 0
    }
}

/// KYVELIX-W111A: structural / functional pseudo-class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pseudo {
    FirstChild,
    LastChild,
    OnlyChild,
    FirstOfType,
    LastOfType,
    OnlyOfType,
    Root,
    Empty,
    /// `:link` / `:any-link` — the dom crate has no style/URL layer, so these
    /// never match (matching every `a[href]` would be a false positive).
    Link,
    Scope,
    /// `:nth-child(An+B of S)`, `:nth-last-child`, `:nth-of-type`,
    /// `:nth-last-of-type`.
    Nth {
        nth: Nth,
        from_end: bool,
        of_type: bool,
        /// The `of S` selector list, when present.
        of: Vec<Selector>,
    },
    /// `:not(S, …)`.
    Not(Vec<Selector>),
    /// `:is(S, …)` / `:matches(S, …)`.
    Is(Vec<Selector>),
    /// `:where(S, …)`.
    Where(Vec<Selector>),
    /// `:has(> S)` / `:has(+ S)` / `:has(~ S)` / `:has(S)`.
    Has {
        combinator: Combinator,
        selectors: Vec<Selector>,
    },
    /// An unrecognised pseudo-class. Never matches (spec: invalid selectors
    /// are a parse error, but a *valid* unknown pseudo must not match
    /// everything).
    Unknown(String),
}

/// KYVELIX-W111A: a combinator between two compound selectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Combinator {
    Descendant,
    Child,
    NextSibling,
    SubsequentSibling,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selector {
    /// `*` (or an empty compound).
    Universal,
    Tag(String),
    Id(String),
    Class(String),
    Attribute(AttrSel),
    Pseudo(Pseudo),
    /// A compound selector: every part must match the same element.
    Compound(Vec<Selector>),
    /// A complex selector: `left <combinator> right`.
    Complex {
        left: Box<Selector>,
        combinator: Combinator,
        right: Box<Selector>,
    },
    /// A selector list (`a, b`) — used inside `:is()` / `:not()` / `:has()`.
    List(Vec<Selector>),
}

/// KYVELIX-W111A: split a selector list on top-level commas (commas inside
/// `:is(...)` / `:not(...)` / `[...]` / quotes are not separators).
fn split_top_level(s: &str, sep: char) -> Vec<&str> {
    // KYVELIX-W400A: borrowed slices instead of one String per part.
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut start = 0usize;
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => quote = Some(c),
            '\\' => {
                let _ = chars.next();
            }
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            c if c == sep && depth == 0 => {
                out.push(&s[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

pub(crate) fn parse_selector_group(s: &str) -> Result<Vec<Selector>, SelectorError> {
    let mut results = Vec::new();
    for part in split_top_level(s, ',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(SelectorError::Empty);
        }
        results.push(parse_selector(part)?);
    }
    if results.is_empty() {
        return Err(SelectorError::Empty);
    }
    Ok(results)
}

/// KYVELIX-W111A: a cursor over a selector string. Every `bump`-style helper
/// consumes at least one character, so the parser can never spin.
///
/// KYVELIX-W400A: byte-indexed over the input `&str` instead of collecting a
/// `Vec<char>` per selector parse (one heap allocation per query removed).
/// Direct `pos += 1` / `+= 2` sites only step over ASCII delimiters.
struct SelCursor<'a> {
    s: &'a str,
    pos: usize,
}

impl<'a> SelCursor<'a> {
    fn new(s: &'a str) -> Self {
        SelCursor { s, pos: 0 }
    }

    fn peek(&self) -> Option<char> {
        self.s.get(self.pos..).and_then(|r| r.chars().next())
    }

    fn peek_at(&self, n: usize) -> Option<char> {
        self.s.get(self.pos..).and_then(|r| r.chars().nth(n))
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.pos += c.len_utf8();
            true
        } else {
            false
        }
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r' | '\u{c}')) {
            self.pos += 1;
        }
    }

    fn rest(&self) -> String {
        self.s[self.pos..].to_string()
    }

    fn rest_slice(&self) -> &'a str {
        &self.s[self.pos..]
    }

    /// A CSS identifier: `-`/`_`/alphanumeric lead, plus non-ASCII and escapes.
    fn ident(&mut self) -> String {
        let mut out = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || (c as u32) > 0x7f {
                out.push(self.bump().unwrap());
            } else if c == '\\' {
                // CSS escape: take the next character literally.
                self.pos += 1;
                if let Some(esc) = self.bump() {
                    out.push(esc);
                }
            } else {
                break;
            }
        }
        out
    }

    /// A quoted or bare attribute value.
    fn attr_value(&mut self) -> String {
        match self.peek() {
            Some(q @ ('"' | '\'')) => {
                self.pos += 1;
                let mut out = String::new();
                while let Some(c) = self.bump() {
                    if c == q {
                        break;
                    }
                    if c == '\\' {
                        if let Some(esc) = self.bump() {
                            out.push(esc);
                        }
                    } else {
                        out.push(c);
                    }
                }
                out
            }
            _ => {
                let mut out = String::new();
                while let Some(c) = self.peek() {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' || (c as u32) > 0x7f {
                        out.push(self.bump().unwrap());
                    } else {
                        break;
                    }
                }
                out
            }
        }
    }
}

fn parse_selector(s: &str) -> Result<Selector, SelectorError> {
    let mut cur = SelCursor::new(s);
    cur.skip_ws();
    if cur.peek().is_none() {
        return Err(SelectorError::Empty);
    }
    let mut left = parse_compound(&mut cur)?;
    loop {
        // Record where the whitespace run started so a trailing space does
        // not manufacture a descendant combinator.
        let ws_start = cur.pos;
        cur.skip_ws();
        let had_ws = cur.pos > ws_start;
        match cur.peek() {
            None => break,
            Some('>') | Some('+') | Some('~') => {
                let combinator = match cur.bump().unwrap() {
                    '>' => Combinator::Child,
                    '+' => Combinator::NextSibling,
                    _ => Combinator::SubsequentSibling,
                };
                cur.skip_ws();
                let right = parse_compound(&mut cur)?;
                left = Selector::Complex { left: Box::new(left), combinator, right: Box::new(right) };
            }
            Some(',') => break,
            Some(_) if had_ws => {
                let right = parse_compound(&mut cur)?;
                left = Selector::Complex { left: Box::new(left), combinator: Combinator::Descendant, right: Box::new(right) };
            }
            // A stray character that is not a combinator and not preceded by
            // whitespace: stop here rather than looping forever.
            Some(_) => return Err(SelectorError::Invalid(cur.rest())),
        }
    }
    Ok(left)
}

/// KYVELIX-W111A: one compound selector — a run of simple selectors with no
/// combinator between them. Every part is ANDed.
fn parse_compound(cur: &mut SelCursor) -> Result<Selector, SelectorError> {
    let mut parts: Vec<Selector> = Vec::new();
    loop {
        match cur.peek() {
            None => break,
            Some('*') => {
                cur.pos += 1;
                parts.push(Selector::Universal);
            }
            Some('#') => {
                cur.pos += 1;
                parts.push(Selector::Id(cur.ident()));
            }
            Some('.') => {
                cur.pos += 1;
                parts.push(Selector::Class(cur.ident()));
            }
            Some('[') => {
                cur.pos += 1;
                parts.push(parse_attribute(cur)?);
            }
            Some(':') => {
                cur.pos += 1;
                let double = cur.eat(':');
                let mut name = cur.ident();
                name.make_ascii_lowercase();
                let arg = if cur.peek() == Some('(') {
                    cur.pos += 1;
                    let mut depth = 1usize;
                    let mut a = String::new();
                    while let Some(c) = cur.bump() {
                        match c {
                            '(' => {
                                depth += 1;
                                a.push(c);
                            }
                            ')' => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                                a.push(c);
                            }
                            _ => a.push(c),
                        }
                    }
                    if depth != 0 {
                        return Err(SelectorError::Invalid(name));
                    }
                    Some(a)
                } else {
                    None
                };
                parts.push(parse_pseudo(&name, arg, double)?);
            }
            Some('|') => {
                // A leading namespace (`|div`) or a trailing `*|`.
                cur.pos += 1;
                if cur.eat('*') {
                    parts.push(Selector::Universal);
                }
            }
            Some(c) if c.is_ascii_alphabetic() || (c as u32) > 0x7f || c == '\\' => {
                // Optional namespace prefix, then the type selector.
                let mut ns_or_tag = cur.ident();
                if cur.peek() == Some('|') && cur.peek_at(1) != Some('=') {
                    cur.pos += 1;
                    if cur.eat('*') {
                        parts.push(Selector::Universal);
                    }
                    ns_or_tag = cur.ident();
                }
                if !ns_or_tag.is_empty() {
                    parts.push(Selector::Tag(ns_or_tag));
                }
            }
            Some(_) => break,
        }
    }
    match parts.len() {
        0 => Err(SelectorError::Empty),
        1 => Ok(parts.pop().unwrap()),
        _ => Ok(Selector::Compound(parts)),
    }
}

fn parse_attribute(cur: &mut SelCursor) -> Result<Selector, SelectorError> {
    cur.skip_ws();
    let mut name = cur.ident();
    // Optional namespace prefix on the attribute name.
    if cur.peek() == Some('|') && cur.peek_at(1) != Some('=') {
        cur.pos += 1;
        if !cur.eat('*') {
            let _ = cur.ident();
        }
        name = cur.ident();
    }
    cur.skip_ws();
    let op = match cur.peek() {
        None => return Err(SelectorError::UnclosedBracket),
        Some(']') => {
            cur.pos += 1;
            return Ok(Selector::Attribute(AttrSel { name, op: AttrOp::Exists, value: String::new(), case_insensitive: false }));
        }
        Some('=') => {
            cur.pos += 1;
            AttrOp::Equals
        }
        Some('~') if cur.peek_at(1) == Some('=') => {
            cur.pos += 2;
            AttrOp::Includes
        }
        Some('|') if cur.peek_at(1) == Some('=') => {
            cur.pos += 2;
            AttrOp::DashMatch
        }
        Some('^') if cur.peek_at(1) == Some('=') => {
            cur.pos += 2;
            AttrOp::Prefix
        }
        Some('$') if cur.peek_at(1) == Some('=') => {
            cur.pos += 2;
            AttrOp::Suffix
        }
        Some('*') if cur.peek_at(1) == Some('=') => {
            cur.pos += 2;
            AttrOp::Substring
        }
        Some(_) => return Err(SelectorError::Invalid(cur.rest())),
    };
    cur.skip_ws();
    let value = cur.attr_value();
    cur.skip_ws();
    // Optional case-sensitivity flag.
    let mut case_insensitive = false;
    if let Some(flag) = cur.peek() {
        if flag == 'i' || flag == 'I' || flag == 's' || flag == 'S' {
            // Only consume it when it is followed by `]`.
            let save = cur.pos;
            let f = cur.bump().unwrap();
            cur.skip_ws();
            if cur.peek() == Some(']') {
                case_insensitive = f == 'i' || f == 'I';
            } else {
                cur.pos = save;
            }
        }
    }
    if !cur.eat(']') {
        return Err(SelectorError::UnclosedBracket);
    }
    Ok(Selector::Attribute(AttrSel { name, op, value, case_insensitive }))
}

fn parse_pseudo(name: &str, arg: Option<String>, double: bool) -> Result<Selector, SelectorError> {
    if double {
        // `::before` and friends are not element selectors.
        return Ok(Selector::Pseudo(Pseudo::Unknown(format!("::{name}"))));
    }
    let pseudo = match name {
        "first-child" => Pseudo::FirstChild,
        "last-child" => Pseudo::LastChild,
        "only-child" => Pseudo::OnlyChild,
        "first-of-type" => Pseudo::FirstOfType,
        "last-of-type" => Pseudo::LastOfType,
        "only-of-type" => Pseudo::OnlyOfType,
        "root" => Pseudo::Root,
        "empty" => Pseudo::Empty,
        "link" | "any-link" => Pseudo::Link,
        "scope" => Pseudo::Scope,
        "nth-child" | "nth-last-child" | "nth-of-type" | "nth-last-of-type" => {
            let arg = arg.ok_or_else(|| SelectorError::Invalid(name.to_string()))?;
            let (nth_part, of_part) = match arg.find(" of ") {
                Some(i) => (&arg[..i], Some(arg[i + 4..].trim().to_string())),
                None => (arg.trim(), None),
            };
            let nth = Nth::parse(nth_part).ok_or_else(|| SelectorError::Invalid(arg.clone()))?;
            let of = match of_part {
                Some(s) if !s.is_empty() => parse_selector_group(&s)?,
                _ => Vec::new(),
            };
            Pseudo::Nth {
                nth,
                from_end: name.contains("last"),
                of_type: name.contains("of-type"),
                of,
            }
        }
        "not" | "matches" => {
            let arg = arg.ok_or_else(|| SelectorError::Invalid(name.to_string()))?;
            Pseudo::Not(parse_selector_group(&arg)?)
        }
        "is" | "any" => {
            let arg = arg.ok_or_else(|| SelectorError::Invalid(name.to_string()))?;
            Pseudo::Is(parse_selector_group(&arg)?)
        }
        "where" => {
            let arg = arg.ok_or_else(|| SelectorError::Invalid(name.to_string()))?;
            Pseudo::Where(parse_selector_group(&arg)?)
        }
        "has" => {
            let arg = arg.ok_or_else(|| SelectorError::Invalid(name.to_string()))?;
            let mut inner = SelCursor::new(&arg);
            inner.skip_ws();
            let combinator = match inner.peek() {
                Some('>') => {
                    inner.pos += 1;
                    Combinator::Child
                }
                Some('+') => {
                    inner.pos += 1;
                    Combinator::NextSibling
                }
                Some('~') => {
                    inner.pos += 1;
                    Combinator::SubsequentSibling
                }
                _ => Combinator::Descendant,
            };
            inner.skip_ws();
            let selectors = parse_selector_group(inner.rest_slice())?;
            Pseudo::Has { combinator, selectors }
        }
        other => Pseudo::Unknown(other.to_string()),
    };
    Ok(Selector::Pseudo(pseudo))
}

impl Selector {
    pub(crate) fn matches(&self, doc: &Document, id: NodeId) -> bool {
        match self {
            Selector::Universal => true,
            // Type selectors are ASCII case-insensitive; the parser already
            // lowercases tag names, so a case-sensitive compare made `DIV`
            // match nothing.
            Selector::Tag(name) => doc
                .node(id)
                .and_then(|n| n.tag_name())
                .map(|t| t.eq_ignore_ascii_case(name))
                .unwrap_or(false),
            Selector::Id(name) => doc.node(id).and_then(|n| n.id()) == Some(name.as_str()),
            Selector::Class(name) => doc.node(id).map(|n| n.has_class(name)).unwrap_or(false),
            Selector::Attribute(attr) => attr_matches(doc, id, attr),
            Selector::Pseudo(p) => pseudo_matches(doc, id, p),
            Selector::Compound(parts) => {
                // KYVELIX-W393A: fetch the node payload once for the whole
                // compound instead of once per simple selector part.
                let Some(node) = doc.node(id) else { return false };
                for part in parts {
                    let ok = match part {
                        Selector::Universal => true,
                        Selector::Tag(name) => node
                            .tag_name()
                            .map(|t| t.eq_ignore_ascii_case(name))
                            .unwrap_or(false),
                        Selector::Id(name) => node.id() == Some(name.as_str()),
                        Selector::Class(name) => node.has_class(name),
                        Selector::Attribute(attr) => attr_matches_node(node, attr),
                        other => other.matches(doc, id),
                    };
                    if !ok {
                        return false;
                    }
                }
                true
            }
            Selector::List(list) => list.iter().any(|s| s.matches(doc, id)),
            Selector::Complex { left, combinator, right } => {
                if !right.matches(doc, id) {
                    return false;
                }
                match combinator {
                    Combinator::Descendant => {
                        let mut current = doc.parent(id);
                        while let Some(p) = current {
                            if left.matches(doc, p) {
                                return true;
                            }
                            current = doc.parent(p);
                        }
                        false
                    }
                    Combinator::Child => doc.parent(id).map(|p| left.matches(doc, p)).unwrap_or(false),
                    Combinator::NextSibling => prev_element_sibling(doc, id)
                        .map(|p| left.matches(doc, p))
                        .unwrap_or(false),
                    Combinator::SubsequentSibling => {
                        let mut current = prev_element_sibling(doc, id);
                        while let Some(p) = current {
                            if left.matches(doc, p) {
                                return true;
                            }
                            current = prev_element_sibling(doc, p);
                        }
                        false
                    }
                }
            }
        }
    }
}

/// KYVELIX-W111A: the previous *element* sibling (text nodes are skipped —
/// structural pseudo-classes and sibling combinators count elements only).
fn prev_element_sibling(doc: &Document, id: NodeId) -> Option<NodeId> {
    // KYVELIX-W393A: follow the sibling column instead of scanning the
    // parent's whole child list (O(k) vs O(siblings), no position() pass).
    let mut cur = doc.prev_sibling(id);
    while let Some(s) = cur {
        if doc.arena.node_type(s) == Some(crate::soa::NodeType::Element) {
            return Some(s);
        }
        cur = doc.prev_sibling(s);
    }
    None
}

/// KYVELIX-W111A: the next *element* sibling.
fn next_element_sibling(doc: &Document, id: NodeId) -> Option<NodeId> {
    let mut cur = doc.next_sibling(id);
    while let Some(s) = cur {
        if doc.arena.node_type(s) == Some(crate::soa::NodeType::Element) {
            return Some(s);
        }
        cur = doc.next_sibling(s);
    }
    None
}

/// KYVELIX-W111A: element children of `parent`, in document order.
fn element_children(doc: &Document, parent: NodeId) -> Vec<NodeId> {
    doc.children(parent)
        .unwrap_or(&[])
        .iter()
        .copied()
        .filter(|c| doc.arena.node_type(*c) == Some(crate::soa::NodeType::Element))
        .collect()
}

/// KYVELIX-W111A: 1-based index of `id` among its parent's element children.
/// KYVELIX-W393A: O(1) via the maintained `element_index` hot column.
fn element_index(doc: &Document, id: NodeId) -> Option<usize> {
    match doc.arena.element_index(id) {
        0 => None,
        i => Some(i as usize),
    }
}

fn attr_matches(doc: &Document, id: NodeId, attr: &AttrSel) -> bool {
    match doc.node(id) {
        Some(node) => attr_matches_node(node, attr),
        None => false,
    }
}

fn attr_matches_node(node: &Node, attr: &AttrSel) -> bool {
    let Some(value) = node.get_attr(&attr.name) else {
        return false;
    };
    if attr.op == AttrOp::Exists {
        return true;
    }
    // KYVELIX-W393A: borrow the attribute value; no per-candidate String
    // clones (the old path allocated two Strings per node per query).
    let (hay, needle): (&str, &str) = if attr.case_insensitive {
        // Case-insensitive compares are rare; allocate only on this branch.
        let h = value.to_ascii_lowercase();
        let n = attr.value.to_ascii_lowercase();
        return attr_op_matches(attr.op, &h, &n);
    } else {
        (value, attr.value.as_str())
    };
    attr_op_matches(attr.op, hay, needle)
}

fn attr_op_matches(op: AttrOp, hay: &str, needle: &str) -> bool {
    match op {
        AttrOp::Exists => true,
        AttrOp::Equals => hay == needle,
        AttrOp::Includes => hay.split_whitespace().any(|tok| tok == needle),
        AttrOp::DashMatch => {
            hay == needle
                || (hay.len() > needle.len()
                    && hay.starts_with(needle)
                    && hay.as_bytes()[needle.len()] == b'-')
        }
        AttrOp::Prefix => !needle.is_empty() && hay.starts_with(needle),
        AttrOp::Suffix => !needle.is_empty() && hay.ends_with(needle),
        AttrOp::Substring => !needle.is_empty() && hay.contains(needle),
    }
}

fn pseudo_matches(doc: &Document, id: NodeId, p: &Pseudo) -> bool {
    match p {
        Pseudo::FirstChild => element_index(doc, id) == Some(1),
        Pseudo::LastChild => {
            // KYVELIX-W393A: O(1) via element ordinal/count columns.
            let Some(parent) = doc.parent(id) else { return false };
            doc.arena.element_index(id) != 0
                && doc.arena.element_index(id) == doc.arena.element_count(parent)
        }
        Pseudo::OnlyChild => {
            let Some(parent) = doc.parent(id) else { return false };
            doc.arena.element_index(id) != 0 && doc.arena.element_count(parent) == 1
        }
        Pseudo::FirstOfType | Pseudo::LastOfType | Pseudo::OnlyOfType => {
            let Some(tag) = doc.node(id).and_then(|n| n.tag_name()) else { return false };
            // The document element has no parent: original semantics said
            // `*-of-type` never matched a detached/root node.
            if doc.parent(id).is_none() {
                return false;
            }
            let has_prev_same = |mut cur: Option<NodeId>| -> bool {
                while let Some(s) = cur {
                    if doc.arena.node_type(s) != Some(crate::soa::NodeType::Element) {
                        cur = doc.prev_sibling(s);
                        continue;
                    }
                    if doc.node(s).and_then(|n| n.tag_name()).map(|t| t.eq_ignore_ascii_case(tag)).unwrap_or(false) {
                        return true;
                    }
                    cur = doc.prev_sibling(s);
                }
                false
            };
            match p {
                Pseudo::FirstOfType => !has_prev_same(doc.prev_sibling(id)),
                Pseudo::LastOfType => {
                    // Walk forward: any later element with the same tag?
                    let mut cur = doc.next_sibling(id);
                    while let Some(s) = cur {
                        if doc.arena.node_type(s) == Some(crate::soa::NodeType::Element)
                            && doc.node(s).and_then(|n| n.tag_name()).map(|t| t.eq_ignore_ascii_case(tag)).unwrap_or(false)
                        {
                            return false;
                        }
                        cur = doc.next_sibling(s);
                    }
                    true
                }
                _ => {
                    if has_prev_same(doc.prev_sibling(id)) {
                        return false;
                    }
                    let mut cur = doc.next_sibling(id);
                    while let Some(s) = cur {
                        if doc.arena.node_type(s) == Some(crate::soa::NodeType::Element)
                            && doc.node(s).and_then(|n| n.tag_name()).map(|t| t.eq_ignore_ascii_case(tag)).unwrap_or(false)
                        {
                            return false;
                        }
                        cur = doc.next_sibling(s);
                    }
                    true
                }
            }
        }
        Pseudo::Root => doc.parent(id).is_none(),
        // `:scope` with no explicit scope root is the document element.
        Pseudo::Scope => doc.parent(id).is_none(),
        // Selectors 4: only element nodes and non-empty content nodes affect
        // emptiness — comments and processing instructions do not.
        Pseudo::Empty => {
            if !doc.node(id).map(|n| n.is_element()).unwrap_or(false) {
                return false;
            }
            doc.children(id)
                .map(|c| {
                    c.iter().all(|&child| {
                        doc.node(child)
                            .map(|n| match &n.data {
                                NodeData::Text(t) => t.is_empty(),
                                NodeData::Comment(_) => true,
                                NodeData::ProcessingInstruction { .. } => true,
                                _ => false,
                            })
                            .unwrap_or(true)
                    })
                })
                .unwrap_or(true)
        }
        Pseudo::Link => false,
        Pseudo::Nth { nth, from_end, of_type, of } => {
            let Some(parent) = doc.parent(id) else { return false };
            if *of_type {
                let Some(tag) = doc.node(id).and_then(|n| n.tag_name()) else { return false };
                // Walk siblings in the needed direction, counting same-type
                // elements. No child-list Vec, no full-parent rebuild.
                let mut count = 0usize;
                let mut cur = if *from_end { doc.next_sibling(id) } else { doc.prev_sibling(id) };
                while let Some(s) = cur {
                    if doc.arena.node_type(s) == Some(crate::soa::NodeType::Element)
                        && doc.node(s).and_then(|n| n.tag_name()).map(|t| t.eq_ignore_ascii_case(tag)).unwrap_or(false)
                    {
                        count += 1;
                    }
                    cur = if *from_end { doc.next_sibling(s) } else { doc.prev_sibling(s) };
                }
                return nth.matches(count + 1);
            }
            if of.is_empty() {
                // O(1): ordinal/count columns maintained on mutation.
                let ord = doc.arena.element_index(id) as usize;
                if ord == 0 {
                    return false;
                }
                let one_based = if *from_end {
                    doc.arena.element_count(parent) as usize - ord + 1
                } else {
                    ord
                };
                return nth.matches(one_based);
            }
            if !of.iter().any(|sel| sel.matches(doc, id)) {
                return false;
            }
            let mut count = 0usize;
            let mut cur = if *from_end { doc.next_sibling(id) } else { doc.prev_sibling(id) };
            while let Some(s) = cur {
                if doc.arena.node_type(s) == Some(crate::soa::NodeType::Element)
                    && of.iter().any(|sel| sel.matches(doc, s))
                {
                    count += 1;
                }
                cur = if *from_end { doc.next_sibling(s) } else { doc.prev_sibling(s) };
            }
            nth.matches(count + 1)
        }
        Pseudo::Not(list) => !list.iter().any(|s| s.matches(doc, id)),
        Pseudo::Is(list) | Pseudo::Where(list) => list.iter().any(|s| s.matches(doc, id)),
        Pseudo::Has { combinator, selectors } => match combinator {
            Combinator::Descendant => {
                // KYVELIX-W393A: one stack for the whole subtree; element
                // children are filtered in place (no Vec per node).
                let mut stack: Vec<NodeId> = Vec::new();
                if let Some(ch) = doc.children(id) {
                    stack.extend(ch.iter().copied());
                }
                while let Some(c) = stack.pop() {
                    if doc.arena.node_type(c) == Some(crate::soa::NodeType::Element)
                        && selectors.iter().any(|s| s.matches(doc, c))
                    {
                        return true;
                    }
                    if let Some(ch) = doc.children(c) {
                        stack.extend(ch.iter().copied());
                    }
                }
                false
            }
            Combinator::Child => element_children(doc, id).iter().any(|c| selectors.iter().any(|s| s.matches(doc, *c))),
            Combinator::NextSibling => next_element_sibling(doc, id)
                .map(|s| selectors.iter().any(|sel| sel.matches(doc, s)))
                .unwrap_or(false),
            Combinator::SubsequentSibling => {
                let mut current = next_element_sibling(doc, id);
                while let Some(s) = current {
                    if selectors.iter().any(|sel| sel.matches(doc, s)) {
                        return true;
                    }
                    current = next_element_sibling(doc, s);
                }
                false
            }
        },
        Pseudo::Unknown(_) => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectorError {
    Empty,
    UnclosedBracket,
    Invalid(String),
}

impl std::fmt::Display for SelectorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SelectorError::Empty => f.write_str(EMPTY_MSG),
            SelectorError::UnclosedBracket => f.write_str(UNCLOSED_BRACKET_MSG),
            SelectorError::Invalid(s) => {
                let mut buf = String::with_capacity(INVALID_PREFIX.len() + s.len());
                buf.push_str(INVALID_PREFIX);
                buf.push_str(s);
                f.write_str(&buf)
            }
        }
    }
}

const EMPTY_MSG: &str = "Empty selector";
const UNCLOSED_BRACKET_MSG: &str = "Unclosed bracket";
const INVALID_PREFIX: &str = "Invalid selector: ";

impl std::error::Error for SelectorError {}
