//! KYVELIX-W466A — script-facing DOM facade over the Rust arena.
//!
//! `ScriptDom` is a thin, handle-based facade over `Document` for page
//! scripts (cdp/jsrt bridge). Every node argument/result is a
//! generation-checked [`WrapperHandle`] (8 bytes, no JS references in Rust).
//!
//! * **Reads** use the existing arena/scan-cache APIs (`&self`).
//! * **Mutations** that the W445A journal supports (`setAttribute`,
//!   `removeAttribute`, `textContent`, `classList`, `style`, `appendChild`,
//!   `insertBefore`, `removeChild`, `replaceChild`) enqueue typed ops from
//!   `&self`; they become visible in the arena at a sync drain point
//!   ([`ScriptDom::drain`] / [`ScriptDom::drain_document`]).
//! * **Node creation** and `innerHTML`/`outerHTML` setters need `&mut
//!   Document`; they take `&mut self` and use `Arc::get_mut` (the facade must
//!   own the only `Arc<Document>` clone, or cdp can call the `*_in` helpers
//!   with an exclusive `&mut Document`).
//! * **Events** live in a per-document interior-mutable registry
//!   (`Document::script_events`) with capture/target/bubble dispatch,
//!   stopPropagation/stopImmediatePropagation/preventDefault, listener
//!   identity/removal, `once`, detached nodes, a shadow-boundary stub,
//!   per-document isolation and navigation teardown.
//! * **MutationObserver** hooks live in `Document::script_observers` and are
//!   fed by `mutation::queue_mutation` (records delivered via
//!   [`ScriptDom::take_mutation_records`]).
//! * **Custom elements** are a stub over `Document::script_custom_elements`
//!   (define / enqueue / process upgrades).

use crate::arena::NodeData;
use crate::custom_elements::{
    CustomElementDefinition, CustomElementError, CustomElementRegistry,
};
use crate::document::{Document, DomError, SelectorError};
use crate::events::EventPhase;
use crate::journal::{
    AppliedStats, ClassListAction, EnqueueOutcome, JournalError, StyleAction,
};
use crate::mutation::{MutationObserverInit, MutationRecord, MutationType};
use crate::node::{NodeFlags, NodeId};
use crate::soa::NodeType;
use crate::wrapper::WrapperHandle;
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, MutexGuard};

/// Callback invoked by the script event dispatcher. The event is shared
/// (`&ScriptEvent`) and carries interior-mutable dispatch flags so listeners
/// can call `stopPropagation` / `preventDefault` during dispatch.
pub type ScriptListenerFn = Arc<dyn Fn(&ScriptEvent) + Send + Sync>;

/// Monotonic listener identity (returned by `addEventListener`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ListenerId(pub u64);

impl ListenerId {
    pub fn raw(self) -> u64 {
        self.0
    }
}

/// Monotonic MutationObserver identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ObserverId(pub u64);

impl ObserverId {
    pub fn raw(self) -> u64 {
        self.0
    }
}

/// `addEventListener` options (capture / once / passive).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AddEventListenerOptions {
    pub capture: bool,
    pub once: bool,
    pub passive: bool,
}

impl AddEventListenerOptions {
    pub fn capture() -> Self {
        Self {
            capture: true,
            ..Default::default()
        }
    }

    pub fn once() -> Self {
        Self {
            once: true,
            ..Default::default()
        }
    }
}

/// `document.readyState` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadyState {
    Loading,
    Interactive,
    Complete,
}

impl ReadyState {
    pub fn as_str(self) -> &'static str {
        match self {
            ReadyState::Loading => "loading",
            ReadyState::Interactive => "interactive",
            ReadyState::Complete => "complete",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "loading" => Some(ReadyState::Loading),
            "interactive" => Some(ReadyState::Interactive),
            "complete" => Some(ReadyState::Complete),
            _ => None,
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            ReadyState::Loading => 0,
            ReadyState::Interactive => 1,
            ReadyState::Complete => 2,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => ReadyState::Interactive,
            2 => ReadyState::Complete,
            _ => ReadyState::Loading,
        }
    }
}

/// Script-facing event object. Dispatch flags are atomics so listeners get
/// `&ScriptEvent` and can still stop propagation / prevent default.
pub struct ScriptEvent {
    type_: String,
    bubbles: bool,
    cancelable: bool,
    composed: bool,
    is_trusted: bool,
    time_stamp: f64,
    target: AtomicU64,
    current_target: AtomicU64,
    event_phase: AtomicU8,
    default_prevented: AtomicBool,
    propagation_stopped: AtomicBool,
    immediate_propagation_stopped: AtomicBool,
}

impl fmt::Debug for ScriptEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScriptEvent")
            .field("type", &self.type_)
            .field("bubbles", &self.bubbles)
            .field("cancelable", &self.cancelable)
            .field("phase", &self.event_phase())
            .field("default_prevented", &self.default_prevented())
            .finish()
    }
}

impl ScriptEvent {
    pub fn new(type_: &str, bubbles: bool, cancelable: bool) -> Self {
        Self {
            type_: type_.to_string(),
            bubbles,
            cancelable,
            composed: false,
            is_trusted: false,
            time_stamp: 0.0,
            target: AtomicU64::new(0),
            current_target: AtomicU64::new(0),
            event_phase: AtomicU8::new(EventPhase::None as u8),
            default_prevented: AtomicBool::new(false),
            propagation_stopped: AtomicBool::new(false),
            immediate_propagation_stopped: AtomicBool::new(false),
        }
    }

    pub fn with_composed(mut self, composed: bool) -> Self {
        self.composed = composed;
        self
    }

    pub fn set_trusted(&mut self, trusted: bool) {
        self.is_trusted = trusted;
    }

    pub fn set_time_stamp(&mut self, ts: f64) {
        self.time_stamp = ts;
    }

    pub fn type_(&self) -> &str {
        &self.type_
    }

    pub fn bubbles(&self) -> bool {
        self.bubbles
    }

    pub fn cancelable(&self) -> bool {
        self.cancelable
    }

    pub fn composed(&self) -> bool {
        self.composed
    }

    pub fn is_trusted(&self) -> bool {
        self.is_trusted
    }

    pub fn time_stamp(&self) -> f64 {
        self.time_stamp
    }

    pub fn target(&self) -> Option<WrapperHandle> {
        decode_handle(self.target.load(Ordering::Relaxed))
    }

    pub fn current_target(&self) -> Option<WrapperHandle> {
        decode_handle(self.current_target.load(Ordering::Relaxed))
    }

    pub fn event_phase(&self) -> EventPhase {
        match self.event_phase.load(Ordering::Relaxed) {
            1 => EventPhase::Capturing,
            2 => EventPhase::AtTarget,
            3 => EventPhase::Bubbling,
            _ => EventPhase::None,
        }
    }

    pub fn default_prevented(&self) -> bool {
        self.default_prevented.load(Ordering::Relaxed)
    }

    pub fn prevent_default(&self) {
        if self.cancelable {
            self.default_prevented.store(true, Ordering::Relaxed);
        }
    }

    pub fn stop_propagation(&self) {
        self.propagation_stopped.store(true, Ordering::Relaxed);
    }

    pub fn stop_immediate_propagation(&self) {
        self.immediate_propagation_stopped
            .store(true, Ordering::Relaxed);
        self.propagation_stopped.store(true, Ordering::Relaxed);
    }

    pub fn propagation_stopped(&self) -> bool {
        self.propagation_stopped.load(Ordering::Relaxed)
    }

    pub fn immediate_propagation_stopped(&self) -> bool {
        self.immediate_propagation_stopped.load(Ordering::Relaxed)
    }

    fn set_target(&self, handle: Option<WrapperHandle>) {
        self.target
            .store(encode_handle(handle), Ordering::Relaxed);
    }

    fn set_current_target(&self, handle: Option<WrapperHandle>) {
        self.current_target
            .store(encode_handle(handle), Ordering::Relaxed);
    }

    fn set_phase(&self, phase: EventPhase) {
        self.event_phase.store(phase as u8, Ordering::Relaxed);
    }
}

#[inline]
fn encode_handle(handle: Option<WrapperHandle>) -> u64 {
    match handle {
        Some(h) if h.is_valid() => h.to_u64(),
        _ => 0,
    }
}

#[inline]
fn decode_handle(raw: u64) -> Option<WrapperHandle> {
    if raw == 0 {
        None
    } else {
        let h = WrapperHandle::from_u64(raw);
        if h.is_valid() {
            Some(h)
        } else {
            None
        }
    }
}

struct ListenerEntry {
    id: ListenerId,
    node_generation: u32,
    key: u64,
    capture: bool,
    once: bool,
    is_handler: bool,
    alive: Arc<AtomicBool>,
    callback: ScriptListenerFn,
}

struct ListenerSnapshot {
    id: ListenerId,
    once: bool,
    alive: Arc<AtomicBool>,
    callback: ScriptListenerFn,
}

/// Per-document script event listener registry (interior-mutable).
#[derive(Default)]
pub struct ScriptEventRegistry {
    listeners: HashMap<NodeId, HashMap<String, Vec<ListenerEntry>>>,
    id_index: HashMap<u64, (NodeId, String)>,
    next_id: u64,
    count: usize,
}

impl fmt::Debug for ScriptEventRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScriptEventRegistry")
            .field("listener_count", &self.count)
            .finish()
    }
}

impl ScriptEventRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn listener_count(&self) -> usize {
        self.count
    }

    pub fn clear(&mut self) {
        for by_type in self.listeners.values() {
            for list in by_type.values() {
                for e in list {
                    e.alive.store(false, Ordering::Relaxed);
                }
            }
        }
        self.listeners.clear();
        self.id_index.clear();
        self.count = 0;
    }

    fn add(
        &mut self,
        node: NodeId,
        node_generation: u32,
        event_type: &str,
        key: u64,
        capture: bool,
        once: bool,
        passive: bool,
        is_handler: bool,
        callback: ScriptListenerFn,
    ) -> ListenerId {
        if key != 0 && !is_handler {
            if let Some(by_type) = self.listeners.get(&node) {
                if let Some(list) = by_type.get(event_type) {
                    if let Some(e) = list
                        .iter()
                        .find(|e| e.key == key && e.capture == capture && !e.is_handler)
                    {
                        return e.id;
                    }
                }
            }
        }
        self.next_id += 1;
        let id = ListenerId(self.next_id);
        let alive = Arc::new(AtomicBool::new(true));
        let _ = passive;
        let entry = ListenerEntry {
            id,
            node_generation,
            key,
            capture,
            once,
            is_handler,
            alive,
            callback,
        };
        self.listeners
            .entry(node)
            .or_default()
            .entry(event_type.to_string())
            .or_default()
            .push(entry);
        self.id_index
            .insert(id.0, (node, event_type.to_string()));
        self.count += 1;
        id
    }

    fn remove_by_id_for(&mut self, node: NodeId, event_type: &str, id: ListenerId) -> bool {
        let Some((n, t)) = self.id_index.remove(&id.0) else {
            return false;
        };
        if n != node || t != event_type {
            self.id_index.insert(id.0, (n, t));
            return false;
        }
        let mut removed = false;
        let mut remove_node = false;
        if let Some(by_type) = self.listeners.get_mut(&node) {
            if let Some(list) = by_type.get_mut(&t) {
                if let Some(pos) = list.iter().position(|e| e.id == id) {
                    let e = list.remove(pos);
                    e.alive.store(false, Ordering::Relaxed);
                    removed = true;
                }
                if list.is_empty() {
                    by_type.remove(&t);
                }
            }
            remove_node = by_type.is_empty();
        }
        if remove_node {
            self.listeners.remove(&node);
        }
        if removed {
            self.count = self.count.saturating_sub(1);
        } else {
            self.id_index.insert(id.0, (n, t));
        }
        removed
    }

    fn remove_by_key(
        &mut self,
        node: NodeId,
        event_type: &str,
        key: u64,
        capture: bool,
    ) -> bool {
        let id = self
            .listeners
            .get(&node)
            .and_then(|m| m.get(event_type))
            .and_then(|l| {
                l.iter()
                    .find(|e| e.key == key && e.capture == capture && !e.is_handler)
                    .map(|e| e.id)
            });
        match id {
            Some(id) => self.remove_by_id_for(node, event_type, id),
            None => false,
        }
    }

    fn remove_all_for_node(&mut self, node: NodeId) -> usize {
        let Some(by_type) = self.listeners.remove(&node) else {
            return 0;
        };
        let mut n = 0usize;
        for list in by_type.into_values() {
            for e in list {
                e.alive.store(false, Ordering::Relaxed);
                self.id_index.remove(&e.id.0);
                n += 1;
            }
        }
        self.count = self.count.saturating_sub(n);
        n
    }

    fn set_handler(
        &mut self,
        node: NodeId,
        node_generation: u32,
        event_type: &str,
        handler: Option<ScriptListenerFn>,
    ) -> Option<ListenerId> {
        let existing_id = self
            .listeners
            .get(&node)
            .and_then(|m| m.get(event_type))
            .and_then(|l| l.iter().find(|e| e.is_handler).map(|e| e.id));
        match (existing_id, handler) {
            (Some(id), Some(cb)) => {
                if let Some(by_type) = self.listeners.get_mut(&node) {
                    if let Some(list) = by_type.get_mut(event_type) {
                        if let Some(e) = list.iter_mut().find(|e| e.id == id) {
                            e.callback = cb;
                            e.node_generation = node_generation;
                        }
                    }
                }
                Some(id)
            }
            (Some(id), None) => {
                self.remove_by_id_for(node, event_type, id);
                None
            }
            (None, Some(cb)) => Some(self.add(
                node,
                node_generation,
                event_type,
                0,
                false,
                false,
                false,
                true,
                cb,
            )),
            (None, None) => None,
        }
    }

    fn get_handler(&self, node: NodeId, event_type: &str) -> Option<ListenerId> {
        self.listeners
            .get(&node)
            .and_then(|m| m.get(event_type))
            .and_then(|l| l.iter().find(|e| e.is_handler).map(|e| e.id))
    }

    fn snapshot(
        &self,
        node: NodeId,
        event_type: &str,
        capture_filter: Option<bool>,
        current_generation: u32,
    ) -> Vec<ListenerSnapshot> {
        let Some(by_type) = self.listeners.get(&node) else {
            return Vec::new();
        };
        let Some(list) = by_type.get(event_type) else {
            return Vec::new();
        };
        list.iter()
            .filter(|e| {
                e.node_generation == current_generation
                    && capture_filter.map_or(true, |want| e.capture == want)
            })
            .map(|e| ListenerSnapshot {
                id: e.id,
                once: e.once,
                alive: e.alive.clone(),
                callback: e.callback.clone(),
            })
            .collect()
    }

    fn prune_stale(&mut self, doc: &Document) -> usize {
        let mut to_remove: Vec<(NodeId, String, ListenerId)> = Vec::new();
        for (node, by_type) in &self.listeners {
            let live_gen = doc.arena.slot_generation(*node);
            for (t, list) in by_type {
                for e in list {
                    if live_gen != Some(e.node_generation) || !doc.arena.is_live(*node) {
                        to_remove.push((*node, t.clone(), e.id));
                    }
                }
            }
        }
        let mut n = 0usize;
        for (node, t, id) in to_remove {
            if self.remove_by_id_for(node, &t, id) {
                n += 1;
            }
        }
        n
    }
}

#[derive(Debug)]
struct ScriptObserverEntry {
    id: ObserverId,
    target: NodeId,
    target_generation: u32,
    options: MutationObserverInit,
    records: Vec<MutationRecord>,
}

/// Per-document script-facing MutationObserver registry.
#[derive(Debug, Default)]
pub struct ScriptObserverRegistry {
    entries: Vec<ScriptObserverEntry>,
    /// KYVELIX-W503A: target -> entry indices for O(depth + matches)
    /// dispatch instead of scanning every observer per mutation.
    by_target: std::collections::HashMap<NodeId, Vec<usize>>,
    next_id: u64,
}

impl ScriptObserverRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn count(&self) -> usize {
        self.entries.len()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.by_target.clear();
    }

    fn rebuild_index(&mut self) {
        self.by_target.clear();
        for (i, e) in self.entries.iter().enumerate() {
            self.by_target.entry(e.target).or_default().push(i);
        }
    }

    fn add(
        &mut self,
        target: NodeId,
        target_generation: u32,
        options: MutationObserverInit,
    ) -> ObserverId {
        self.next_id += 1;
        let id = ObserverId(self.next_id);
        let idx = self.entries.len();
        self.entries.push(ScriptObserverEntry {
            id,
            target,
            target_generation,
            options,
            records: Vec::new(),
        });
        self.by_target.entry(target).or_default().push(idx);
        id
    }

    fn remove(&mut self, id: ObserverId) -> bool {
        if let Some(pos) = self.entries.iter().position(|e| e.id == id) {
            self.entries.remove(pos);
            self.rebuild_index();
            true
        } else {
            false
        }
    }

    fn take_records(&mut self, id: ObserverId) -> Vec<MutationRecord> {
        match self.entries.iter_mut().find(|e| e.id == id) {
            Some(e) => std::mem::take(&mut e.records),
            None => Vec::new(),
        }
    }

    fn take_all(&mut self) -> Vec<(ObserverId, Vec<MutationRecord>)> {
        let mut out = Vec::new();
        for e in &mut self.entries {
            if !e.records.is_empty() {
                out.push((e.id, std::mem::take(&mut e.records)));
            }
        }
        out
    }

    fn queue(&mut self, doc: &Document, record: &MutationRecord) {
        // KYVELIX-W503A: walk the target's ancestor chain once and look up
        // observers registered at each node (O(depth + matches)).
        let mut chain: smallvec::SmallVec<[NodeId; 16]> = smallvec::SmallVec::new();
        let mut cur = Some(record.target);
        while let Some(n) = cur {
            chain.push(n);
            cur = doc.parent(n);
        }
        let by_target = &self.by_target;
        let entries = &mut self.entries;
        for (depth, &node) in chain.iter().enumerate() {
            let Some(idxs) = by_target.get(&node) else {
                continue;
            };
            for &idx in idxs {
                let Some(entry) = entries.get_mut(idx) else {
                    continue;
                };
                if entry.target != node {
                    continue;
                }
                if doc.arena.slot_generation(entry.target) != Some(entry.target_generation) {
                    continue;
                }
                if depth > 0 && !entry.options.subtree {
                    continue;
                }
                let ok = match &record.mutation_type {
                    MutationType::ChildList => entry.options.child_list,
                    MutationType::Attributes => entry.options.attributes,
                    MutationType::CharacterData => entry.options.character_data,
                    MutationType::Subtree => entry.options.subtree,
                };
                if ok {
                    crate::mutation::push_record_bounded(&mut entry.records, record.clone());
                }
            }
        }
    }
}

/// Called by `mutation::queue_mutation` when script observers are registered.
pub(crate) fn queue_script_mutation(doc: &Document, record: &MutationRecord) {
    let mut reg = doc
        .script_observers
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    reg.queue(doc, record);
}

/// Errors returned by the script DOM facade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptDomError {
    StaleHandle(WrapperHandle),
    WrongNodeType,
    SharedDocument,
    Dom(DomError),
    Selector(SelectorError),
    Journal(JournalError),
    InvalidArgument(String),
    CustomElement(CustomElementError),
}

impl fmt::Display for ScriptDomError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScriptDomError::StaleHandle(h) => write!(
                f,
                "stale wrapper handle (slot={}, generation={})",
                h.slot(),
                h.generation()
            ),
            ScriptDomError::WrongNodeType => f.write_str("wrong node type"),
            ScriptDomError::SharedDocument => {
                f.write_str("document Arc is shared; exclusive access required")
            }
            ScriptDomError::Dom(e) => write!(f, "DOM error: {e}"),
            ScriptDomError::Selector(e) => write!(f, "selector error: {e}"),
            ScriptDomError::Journal(e) => write!(f, "journal error: {e}"),
            ScriptDomError::InvalidArgument(m) => write!(f, "invalid argument: {m}"),
            ScriptDomError::CustomElement(e) => write!(f, "custom element error: {e}"),
        }
    }
}

impl std::error::Error for ScriptDomError {}

impl From<DomError> for ScriptDomError {
    fn from(e: DomError) -> Self {
        ScriptDomError::Dom(e)
    }
}

impl From<SelectorError> for ScriptDomError {
    fn from(e: SelectorError) -> Self {
        ScriptDomError::Selector(e)
    }
}

impl From<JournalError> for ScriptDomError {
    fn from(e: JournalError) -> Self {
        ScriptDomError::Journal(e)
    }
}

impl From<CustomElementError> for ScriptDomError {
    fn from(e: CustomElementError) -> Self {
        ScriptDomError::CustomElement(e)
    }
}

fn lock_events(doc: &Document) -> MutexGuard<'_, ScriptEventRegistry> {
    doc.script_events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn lock_observers(doc: &Document) -> MutexGuard<'_, ScriptObserverRegistry> {
    doc.script_observers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn lock_custom(doc: &Document) -> MutexGuard<'_, CustomElementRegistry> {
    doc.script_custom_elements
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Handle-based script DOM facade over a shared `Document`.
///
/// Cloning is cheap (`Arc` clone). Reads and journaled mutations work from
/// `&self`; creation / `innerHTML` / `outerHTML` setters / drain take
/// `&mut self` and require the facade to hold the only `Arc<Document>`
/// reference (otherwise `ScriptDomError::SharedDocument`).
#[derive(Clone)]
pub struct ScriptDom {
    doc: Arc<Document>,
}

impl ScriptDom {
    /// Wrap an owned document (facade owns the only `Arc`).
    pub fn new(doc: Document) -> Self {
        Self { doc: Arc::new(doc) }
    }

    /// Wrap an existing shared document (read + journaled mutations only).
    pub fn from_arc(doc: Arc<Document>) -> Self {
        Self { doc }
    }

    /// Alias for [`ScriptDom::new`].
    pub fn from_document(doc: Document) -> Self {
        Self::new(doc)
    }

    pub fn document(&self) -> &Document {
        &self.doc
    }

    pub fn arc(&self) -> &Arc<Document> {
        &self.doc
    }

    /// Recover the owned document when this facade holds the only `Arc`.
    pub fn into_document(self) -> Result<Document, ScriptDomError> {
        Arc::try_unwrap(self.doc).map_err(|_| ScriptDomError::SharedDocument)
    }

    /// Exclusive `&mut Document` when this facade holds the only `Arc`.
    pub fn try_document_mut(&mut self) -> Result<&mut Document, ScriptDomError> {
        Arc::get_mut(&mut self.doc).ok_or(ScriptDomError::SharedDocument)
    }

    /// Resolve a generation-checked handle to an arena node.
    pub fn resolve(&self, handle: WrapperHandle) -> Result<NodeId, ScriptDomError> {
        self.doc
            .resolve_wrapper_handle(handle)
            .ok_or(ScriptDomError::StaleHandle(handle))
    }

    /// Resolve a handle to a raw `NodeId` (bridge helper).
    pub fn node_id(&self, handle: WrapperHandle) -> Option<NodeId> {
        self.doc.resolve_wrapper_handle(handle)
    }

    /// Ensure/mint a handle for a live node.
    pub fn handle_for_node(&self, node: NodeId) -> Option<WrapperHandle> {
        self.doc.ensure_wrapper_handle(node)
    }

    pub fn journal_pending_len(&self) -> usize {
        self.doc.journal_pending_len()
    }

    pub fn needs_drain(&self) -> bool {
        // KYVELIX-W543A: both checks are lock-free atomic loads (hints kept in
        // sync under their respective locks); the actual drain still takes the
        // locks and applies the exact pending state.
        self.doc.journal.has_pending()
            || self
                .doc
                .script_title_pending
                .load(Ordering::Acquire)
    }

    /// Sync drain point: apply pending journal ops + title override when this
    /// facade holds the only `Arc<Document>`.
    pub fn drain(&mut self) -> Result<AppliedStats, ScriptDomError> {
        if !self.needs_drain() {
            return Ok(AppliedStats::default());
        }
        let doc = Arc::get_mut(&mut self.doc).ok_or(ScriptDomError::SharedDocument)?;
        Ok(Self::drain_document(doc))
    }

    /// Static sync drain point for callers holding `&mut Document` (cdp
    /// write-lock / `Arc::get_mut` path).
    pub fn drain_document(doc: &mut Document) -> AppliedStats {
        let title = {
            let mut guard = doc
                .script_title
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let taken = guard.take();
            doc.script_title_pending.store(false, Ordering::Release);
            taken
        };
        if let Some(t) = title {
            apply_title(doc, &t);
        }
        doc.journal_drain_apply()
    }

    /// Navigation teardown: clear pending journal ops, listeners, observers,
    /// custom elements, cookies, title override and readyState.
    pub fn teardown(&self) {
        self.doc.journal.clear();
        self.doc.clear_script_state();
    }

    /// Clear only event listeners (navigation teardown).
    pub fn clear_event_listeners(&self) {
        self.doc.clear_script_listeners();
    }

    // ------------------------------------------------------------------
    // Node creation (needs exclusive Document)
    // ------------------------------------------------------------------

    pub fn create_element(&mut self, tag: &str) -> Result<WrapperHandle, ScriptDomError> {
        let doc = self.try_document_mut()?;
        let id = doc.create_element(tag);
        let handle = doc
            .ensure_wrapper_handle(id)
            .ok_or(ScriptDomError::StaleHandle(WrapperHandle::INVALID))?;
        let lower = tag.to_ascii_lowercase();
        if lower.contains('-') {
            let mut reg = lock_custom(doc);
            if reg.get(&lower).is_some() {
                reg.enqueue_upgrade(id, lower);
            }
        }
        Ok(handle)
    }

    pub fn create_element_ns(
        &mut self,
        tag: &str,
        ns: Option<&str>,
    ) -> Result<WrapperHandle, ScriptDomError> {
        let doc = self.try_document_mut()?;
        let id = doc.create_element_ns(tag, ns);
        doc.ensure_wrapper_handle(id)
            .ok_or(ScriptDomError::StaleHandle(WrapperHandle::INVALID))
    }

    pub fn create_text_node(&mut self, data: &str) -> Result<WrapperHandle, ScriptDomError> {
        let doc = self.try_document_mut()?;
        let id = doc.create_text(data);
        doc.ensure_wrapper_handle(id)
            .ok_or(ScriptDomError::StaleHandle(WrapperHandle::INVALID))
    }

    pub fn create_comment(&mut self, data: &str) -> Result<WrapperHandle, ScriptDomError> {
        let doc = self.try_document_mut()?;
        let id = doc.create_comment(data);
        doc.ensure_wrapper_handle(id)
            .ok_or(ScriptDomError::StaleHandle(WrapperHandle::INVALID))
    }

    pub fn create_document_fragment(&mut self) -> Result<WrapperHandle, ScriptDomError> {
        let doc = self.try_document_mut()?;
        let id = doc.create_fragment();
        doc.ensure_wrapper_handle(id)
            .ok_or(ScriptDomError::StaleHandle(WrapperHandle::INVALID))
    }

    /// Static creation helpers for callers holding `&mut Document`.
    pub fn create_element_in(doc: &mut Document, tag: &str) -> Option<WrapperHandle> {
        let id = doc.create_element(tag);
        doc.ensure_wrapper_handle(id)
    }

    pub fn create_text_node_in(doc: &mut Document, data: &str) -> Option<WrapperHandle> {
        let id = doc.create_text(data);
        doc.ensure_wrapper_handle(id)
    }

    pub fn create_comment_in(doc: &mut Document, data: &str) -> Option<WrapperHandle> {
        let id = doc.create_comment(data);
        doc.ensure_wrapper_handle(id)
    }

    // ------------------------------------------------------------------
    // Queries
    // ------------------------------------------------------------------

    fn handles_from_nodes(&self, nodes: Vec<NodeId>) -> Vec<WrapperHandle> {
        let mut out = Vec::with_capacity(nodes.len());
        for n in nodes {
            if let Some(h) = self.doc.ensure_wrapper_handle(n) {
                out.push(h);
            }
        }
        out
    }

    pub fn get_element_by_id(&self, id: &str) -> Option<WrapperHandle> {
        let mut out = Vec::new();
        self.doc.get_elements_by_id_into(id, &mut out);
        let node = *out.first()?;
        self.doc.ensure_wrapper_handle(node)
    }

    pub fn query_selector(&self, selector: &str) -> Result<Option<WrapperHandle>, ScriptDomError> {
        let node = self.doc.query_selector(selector)?;
        Ok(node.and_then(|n| self.doc.ensure_wrapper_handle(n)))
    }

    pub fn query_selector_all(
        &self,
        selector: &str,
    ) -> Result<Vec<WrapperHandle>, ScriptDomError> {
        let nodes = self.doc.query_selector_all(selector)?;
        Ok(self.handles_from_nodes(nodes))
    }

    pub fn query_selector_in(
        &self,
        root: WrapperHandle,
        selector: &str,
    ) -> Result<Option<WrapperHandle>, ScriptDomError> {
        let root_node = self.resolve(root)?;
        // KYVELIX-W520A: early-exit first-match cache instead of walking all
        // descendants and building the full result list.
        let first = self.doc.query_selector_in(root_node, selector)?;
        Ok(first.and_then(|n| self.doc.ensure_wrapper_handle(n)))
    }

    pub fn query_selector_all_in(
        &self,
        root: WrapperHandle,
        selector: &str,
    ) -> Result<Vec<WrapperHandle>, ScriptDomError> {
        let root_node = self.resolve(root)?;
        let mut nodes = Vec::new();
        self.doc
            .select_descendants_with(root_node, selector, |id| nodes.push(id))?;
        Ok(self.handles_from_nodes(nodes))
    }

    pub fn get_elements_by_tag_name(&self, tag: &str) -> Vec<WrapperHandle> {
        let nodes = self.doc.get_elements_by_tag_name(tag);
        self.handles_from_nodes(nodes)
    }

    pub fn get_elements_by_class_name(&self, class_names: &str) -> Vec<WrapperHandle> {
        let nodes = self.doc.get_elements_by_class_name(class_names);
        self.handles_from_nodes(nodes)
    }

    pub fn get_elements_by_name(&self, name: &str) -> Vec<WrapperHandle> {
        let nodes = self.doc.get_elements_by_name(name);
        self.handles_from_nodes(nodes)
    }

    pub fn get_elements_by_id(&self, id: &str) -> Vec<WrapperHandle> {
        let nodes = self.doc.get_elements_by_id(id);
        self.handles_from_nodes(nodes)
    }

    fn descendant_elements(&self, root_node: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let _ = self
            .doc
            .select_descendants_with(root_node, "*", |id| out.push(id));
        out
    }

    pub fn get_elements_by_tag_name_in(
        &self,
        root: WrapperHandle,
        tag: &str,
    ) -> Vec<WrapperHandle> {
        let Ok(root_node) = self.resolve(root) else {
            return Vec::new();
        };
        let all = tag == "*";
        let nodes: Vec<NodeId> = self
            .descendant_elements(root_node)
            .into_iter()
            .filter(|&id| {
                if all {
                    return true;
                }
                self.doc
                    .node(id)
                    .and_then(|n| n.tag_name())
                    .map(|t| t.eq_ignore_ascii_case(tag))
                    .unwrap_or(false)
            })
            .collect();
        self.handles_from_nodes(nodes)
    }

    pub fn get_elements_by_class_name_in(
        &self,
        root: WrapperHandle,
        class_names: &str,
    ) -> Vec<WrapperHandle> {
        let Ok(root_node) = self.resolve(root) else {
            return Vec::new();
        };
        let tokens: Vec<&str> = class_names.split_whitespace().collect();
        if tokens.is_empty() {
            return Vec::new();
        }
        let nodes: Vec<NodeId> = self
            .descendant_elements(root_node)
            .into_iter()
            .filter(|&id| {
                let Some(class) = self.doc.node(id).and_then(|n| n.get_attr("class")) else {
                    return false;
                };
                tokens
                    .iter()
                    .all(|t| class.split_whitespace().any(|c| c == *t))
            })
            .collect();
        self.handles_from_nodes(nodes)
    }

    pub fn get_elements_by_name_in(
        &self,
        root: WrapperHandle,
        name: &str,
    ) -> Vec<WrapperHandle> {
        let Ok(root_node) = self.resolve(root) else {
            return Vec::new();
        };
        let nodes: Vec<NodeId> = self
            .descendant_elements(root_node)
            .into_iter()
            .filter(|&id| {
                self.doc
                    .node(id)
                    .and_then(|n| n.get_attr("name"))
                    .map(|v| v == name)
                    .unwrap_or(false)
            })
            .collect();
        self.handles_from_nodes(nodes)
    }

    pub fn get_elements_by_id_in(&self, root: WrapperHandle, id: &str) -> Vec<WrapperHandle> {
        let Ok(root_node) = self.resolve(root) else {
            return Vec::new();
        };
        let nodes: Vec<NodeId> = self
            .descendant_elements(root_node)
            .into_iter()
            .filter(|&id_node| {
                self.doc
                    .node(id_node)
                    .and_then(|n| n.get_attr("id"))
                    .map(|v| v == id)
                    .unwrap_or(false)
            })
            .collect();
        self.handles_from_nodes(nodes)
    }

    pub fn document_element(&self) -> Option<WrapperHandle> {
        self.doc
            .document_element()
            .and_then(|n| self.doc.ensure_wrapper_handle(n))
    }

    pub fn head(&self) -> Option<WrapperHandle> {
        self.doc.head().and_then(|n| self.doc.ensure_wrapper_handle(n))
    }

    pub fn body(&self) -> Option<WrapperHandle> {
        self.doc.body().and_then(|n| self.doc.ensure_wrapper_handle(n))
    }

    // ------------------------------------------------------------------
    // Tree navigation
    // ------------------------------------------------------------------

    pub fn parent_node(&self, handle: WrapperHandle) -> Option<WrapperHandle> {
        let node = self.resolve(handle).ok()?;
        self.doc.parent_handle(node)
    }

    pub fn child_nodes(&self, handle: WrapperHandle) -> Vec<WrapperHandle> {
        let Ok(node) = self.resolve(handle) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        self.doc.children_handles_into(node, &mut out);
        out
    }

    pub fn children(&self, handle: WrapperHandle) -> Vec<WrapperHandle> {
        let Ok(node) = self.resolve(handle) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Some(children) = self.doc.children(node) {
            for &c in children {
                if self.doc.arena.node_type(c) == Some(NodeType::Element) {
                    if let Some(h) = self.doc.ensure_wrapper_handle(c) {
                        out.push(h);
                    }
                }
            }
        }
        out
    }

    pub fn next_sibling(&self, handle: WrapperHandle) -> Option<WrapperHandle> {
        let node = self.resolve(handle).ok()?;
        self.doc.next_sibling_handle(node)
    }

    pub fn previous_sibling(&self, handle: WrapperHandle) -> Option<WrapperHandle> {
        let node = self.resolve(handle).ok()?;
        self.doc.prev_sibling_handle(node)
    }

    pub fn first_child(&self, handle: WrapperHandle) -> Option<WrapperHandle> {
        let node = self.resolve(handle).ok()?;
        self.doc.first_child_handle(node)
    }

    pub fn last_child(&self, handle: WrapperHandle) -> Option<WrapperHandle> {
        let node = self.resolve(handle).ok()?;
        self.doc.last_child_handle(node)
    }

    pub fn first_element_child(&self, handle: WrapperHandle) -> Option<WrapperHandle> {
        let node = self.resolve(handle).ok()?;
        let mut cur = self.doc.first_child(node);
        while let Some(c) = cur {
            if self.doc.arena.node_type(c) == Some(NodeType::Element) {
                return self.doc.ensure_wrapper_handle(c);
            }
            cur = self.doc.next_sibling(c);
        }
        None
    }

    pub fn last_element_child(&self, handle: WrapperHandle) -> Option<WrapperHandle> {
        let node = self.resolve(handle).ok()?;
        let mut cur = self.doc.last_child(node);
        while let Some(c) = cur {
            if self.doc.arena.node_type(c) == Some(NodeType::Element) {
                return self.doc.ensure_wrapper_handle(c);
            }
            cur = self.doc.prev_sibling(c);
        }
        None
    }

    pub fn next_element_sibling(&self, handle: WrapperHandle) -> Option<WrapperHandle> {
        let node = self.resolve(handle).ok()?;
        let mut cur = self.doc.next_sibling(node);
        while let Some(c) = cur {
            if self.doc.arena.node_type(c) == Some(NodeType::Element) {
                return self.doc.ensure_wrapper_handle(c);
            }
            cur = self.doc.next_sibling(c);
        }
        None
    }

    pub fn previous_element_sibling(&self, handle: WrapperHandle) -> Option<WrapperHandle> {
        let node = self.resolve(handle).ok()?;
        let mut cur = self.doc.prev_sibling(node);
        while let Some(c) = cur {
            if self.doc.arena.node_type(c) == Some(NodeType::Element) {
                return self.doc.ensure_wrapper_handle(c);
            }
            cur = self.doc.prev_sibling(c);
        }
        None
    }

    pub fn contains(&self, ancestor: WrapperHandle, node: WrapperHandle) -> bool {
        let (Ok(a), Ok(n)) = (self.resolve(ancestor), self.resolve(node)) else {
            return false;
        };
        let mut cur = Some(n);
        while let Some(c) = cur {
            if c == a {
                return true;
            }
            cur = self.doc.parent(c);
        }
        false
    }

    pub fn is_connected(&self, handle: WrapperHandle) -> bool {
        match self.resolve(handle) {
            Ok(node) => self.doc.is_connected(node),
            Err(_) => false,
        }
    }
}

impl ScriptDom {
    fn enqueue_result(
        &self,
        res: Result<EnqueueOutcome, JournalError>,
        primary: WrapperHandle,
    ) -> Result<u64, ScriptDomError> {
        match res {
            Ok(EnqueueOutcome::Accepted { seq }) | Ok(EnqueueOutcome::Coalesced { seq }) => Ok(seq),
            Ok(EnqueueOutcome::DroppedStale) => Err(ScriptDomError::StaleHandle(primary)),
            Err(e) => Err(ScriptDomError::Journal(e)),
        }
    }

    // ------------------------------------------------------------------
    // Attributes
    // ------------------------------------------------------------------

    pub fn get_attribute(&self, handle: WrapperHandle, name: &str) -> Option<String> {
        let node = self.resolve(handle).ok()?;
        self.doc
            .node(node)
            .and_then(|n| n.get_attr(name))
            .map(|s| s.to_string())
    }

    pub fn has_attribute(&self, handle: WrapperHandle, name: &str) -> bool {
        self.get_attribute(handle, name).is_some()
    }

    pub fn attributes(&self, handle: WrapperHandle) -> Vec<(String, String)> {
        let Ok(node) = self.resolve(handle) else {
            return Vec::new();
        };
        self.doc
            .node(node)
            .and_then(|n| n.data.as_element())
            .map(|e| {
                e.attrs
                    .iter()
                    .map(|a| (a.name.as_str().to_string(), a.value.as_str().to_string()))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn set_attribute(
        &self,
        handle: WrapperHandle,
        name: &str,
        value: &str,
    ) -> Result<u64, ScriptDomError> {
        self.resolve(handle)?;
        let res = self.doc.enqueue_set_attribute(handle, name, value);
        self.enqueue_result(res, handle)
    }

    pub fn remove_attribute(
        &self,
        handle: WrapperHandle,
        name: &str,
    ) -> Result<u64, ScriptDomError> {
        self.resolve(handle)?;
        let res = self.doc.enqueue_remove_attribute(handle, name);
        self.enqueue_result(res, handle)
    }

    pub fn id(&self, handle: WrapperHandle) -> String {
        self.get_attribute(handle, "id").unwrap_or_default()
    }

    pub fn set_id(&self, handle: WrapperHandle, id: &str) -> Result<u64, ScriptDomError> {
        self.set_attribute(handle, "id", id)
    }

    pub fn class_name(&self, handle: WrapperHandle) -> String {
        self.get_attribute(handle, "class").unwrap_or_default()
    }

    pub fn set_class_name(
        &self,
        handle: WrapperHandle,
        class: &str,
    ) -> Result<u64, ScriptDomError> {
        self.set_attribute(handle, "class", class)
    }

    // ------------------------------------------------------------------
    // classList
    // ------------------------------------------------------------------

    pub fn class_list_contains(&self, handle: WrapperHandle, token: &str) -> bool {
        self.get_attribute(handle, "class")
            .map(|c| c.split_whitespace().any(|t| t == token))
            .unwrap_or(false)
    }

    pub fn class_list_item(&self, handle: WrapperHandle, index: usize) -> Option<String> {
        self.get_attribute(handle, "class")
            .and_then(|c| c.split_whitespace().nth(index).map(|s| s.to_string()))
    }

    pub fn class_list_length(&self, handle: WrapperHandle) -> usize {
        self.get_attribute(handle, "class")
            .map(|c| c.split_whitespace().count())
            .unwrap_or(0)
    }

    pub fn class_list_value(&self, handle: WrapperHandle) -> String {
        self.get_attribute(handle, "class").unwrap_or_default()
    }

    pub fn set_class_list_value(
        &self,
        handle: WrapperHandle,
        value: &str,
    ) -> Result<u64, ScriptDomError> {
        self.set_attribute(handle, "class", value)
    }

    pub fn class_list_add(
        &self,
        handle: WrapperHandle,
        token: &str,
    ) -> Result<u64, ScriptDomError> {
        self.resolve(handle)?;
        let res = self
            .doc
            .enqueue_class_list(handle, ClassListAction::Add(token.to_string()));
        self.enqueue_result(res, handle)
    }

    pub fn class_list_remove(
        &self,
        handle: WrapperHandle,
        token: &str,
    ) -> Result<u64, ScriptDomError> {
        self.resolve(handle)?;
        let res = self
            .doc
            .enqueue_class_list(handle, ClassListAction::Remove(token.to_string()));
        self.enqueue_result(res, handle)
    }

    pub fn class_list_toggle(
        &self,
        handle: WrapperHandle,
        token: &str,
        force: Option<bool>,
    ) -> Result<u64, ScriptDomError> {
        self.resolve(handle)?;
        let res = self.doc.enqueue_class_list(
            handle,
            ClassListAction::Toggle {
                token: token.to_string(),
                force,
            },
        );
        self.enqueue_result(res, handle)
    }

    pub fn class_list_replace(
        &self,
        handle: WrapperHandle,
        old: &str,
        new: &str,
    ) -> Result<u64, ScriptDomError> {
        self.resolve(handle)?;
        let res = self.doc.enqueue_class_list(
            handle,
            ClassListAction::Replace {
                old: old.to_string(),
                new: new.to_string(),
            },
        );
        self.enqueue_result(res, handle)
    }

    // ------------------------------------------------------------------
    // Inline style
    // ------------------------------------------------------------------

    pub fn get_style_property(&self, handle: WrapperHandle, property: &str) -> Option<String> {
        let style = self.get_attribute(handle, "style")?;
        crate::journal::style_get_property(Some(&style), property)
    }

    pub fn get_style_css_text(&self, handle: WrapperHandle) -> String {
        let style = self.get_attribute(handle, "style");
        crate::journal::style_css_text(style.as_deref())
    }

    pub fn set_style_property(
        &self,
        handle: WrapperHandle,
        property: &str,
        value: &str,
        priority: Option<&str>,
    ) -> Result<u64, ScriptDomError> {
        self.resolve(handle)?;
        let res = self.doc.enqueue_style(
            handle,
            StyleAction::SetProperty {
                property: property.to_string(),
                value: value.to_string(),
                priority: priority.map(|s| s.to_string()),
            },
        );
        self.enqueue_result(res, handle)
    }

    pub fn remove_style_property(
        &self,
        handle: WrapperHandle,
        property: &str,
    ) -> Result<u64, ScriptDomError> {
        self.resolve(handle)?;
        let res = self
            .doc
            .enqueue_style(handle, StyleAction::RemoveProperty(property.to_string()));
        self.enqueue_result(res, handle)
    }

    pub fn set_style_css_text(
        &self,
        handle: WrapperHandle,
        css: &str,
    ) -> Result<u64, ScriptDomError> {
        self.resolve(handle)?;
        let res = self
            .doc
            .enqueue_style(handle, StyleAction::SetCssText(css.to_string()));
        self.enqueue_result(res, handle)
    }

    // ------------------------------------------------------------------
    // Content / serialization
    // ------------------------------------------------------------------

    pub fn text_content(&self, handle: WrapperHandle) -> Option<String> {
        let node = self.resolve(handle).ok()?;
        Some(self.doc.text_content_cached(node))
    }

    pub fn set_text_content(
        &self,
        handle: WrapperHandle,
        text: &str,
    ) -> Result<u64, ScriptDomError> {
        self.resolve(handle)?;
        let res = self.doc.enqueue_set_text_content(handle, text);
        self.enqueue_result(res, handle)
    }

    pub fn inner_text(&self, handle: WrapperHandle) -> Option<String> {
        let node = self.resolve(handle).ok()?;
        // KYVELIX-W758A: Chrome-compatible innerText (rendered text
        // collection: `script`/`style`/`head` text excluded, block line
        // breaks, whitespace collapsing, `<pre>` preserved) instead of the
        // textContent-like `collect_text_into_cached`.
        Some(self.doc.inner_text(node))
    }

    pub fn set_inner_text(
        &self,
        handle: WrapperHandle,
        text: &str,
    ) -> Result<u64, ScriptDomError> {
        self.set_text_content(handle, text)
    }

    pub fn inner_html(&self, handle: WrapperHandle) -> Option<String> {
        let node = self.resolve(handle).ok()?;
        Some(self.doc.inner_html(node))
    }

    pub fn outer_html(&self, handle: WrapperHandle) -> Option<String> {
        let node = self.resolve(handle).ok()?;
        Some(self.doc.outer_html(node))
    }

    /// `element.innerHTML = html` — parses via the existing HTML fragment
    /// parser and imports the resulting nodes into the arena. Requires
    /// exclusive `Document` access (`&mut self`).
    pub fn set_inner_html(
        &mut self,
        handle: WrapperHandle,
        html: &str,
    ) -> Result<(), ScriptDomError> {
        let doc = self.try_document_mut()?;
        let node = doc
            .resolve_wrapper_handle(handle)
            .ok_or(ScriptDomError::StaleHandle(handle))?;
        let nt = doc
            .arena
            .node_type(node)
            .ok_or(ScriptDomError::StaleHandle(handle))?;
        if nt != NodeType::Element && nt != NodeType::DocumentFragment {
            return Err(ScriptDomError::WrongNodeType);
        }
        let context = if nt == NodeType::Element {
            doc.node(node)
                .and_then(|n| n.tag_name())
                .unwrap_or("div")
                .to_string()
        } else {
            "div".to_string()
        };
        let frag = crate::html::parse_html_fragment(html, &context);
        let frag_children = fragment_children(&frag)?;
        // KYVELIX-W568A: O(children) bulk detach instead of per-child loop.
        let _ = doc.clear_children(node);
        for src_child in frag_children {
            let new_child = import_node_tree(doc, &frag, src_child)?;
            doc.append_child(node, new_child)?;
        }
        Ok(())
    }

    /// `element.outerHTML = html` — parses via the existing HTML fragment
    /// parser and replaces the node in its parent. Requires exclusive
    /// `Document` access (`&mut self`).
    pub fn set_outer_html(
        &mut self,
        handle: WrapperHandle,
        html: &str,
    ) -> Result<(), ScriptDomError> {
        let doc = self.try_document_mut()?;
        let node = doc
            .resolve_wrapper_handle(handle)
            .ok_or(ScriptDomError::StaleHandle(handle))?;
        let Some(parent) = doc.parent(node) else {
            return Ok(());
        };
        let context = doc
            .node(parent)
            .and_then(|n| n.tag_name())
            .unwrap_or("div")
            .to_string();
        let frag = crate::html::parse_html_fragment(html, &context);
        let frag_children = fragment_children(&frag)?;
        let mut imported = Vec::with_capacity(frag_children.len());
        for src_child in frag_children {
            imported.push(import_node_tree(doc, &frag, src_child)?);
        }
        for new_child in imported {
            doc.insert_before(parent, new_child, Some(node))?;
        }
        doc.remove_child(parent, node)?;
        Ok(())
    }

    pub fn node_type(&self, handle: WrapperHandle) -> Option<u8> {
        let node = self.resolve(handle).ok()?;
        let nt = self.doc.arena.node_type(node)?;
        Some(match nt {
            NodeType::Element => 1,
            NodeType::Text => 3,
            NodeType::ProcessingInstruction => 7,
            NodeType::Comment => 8,
            NodeType::Doctype => 10,
            NodeType::DocumentFragment => 11,
            NodeType::Vacant => return None,
        })
    }

    pub fn tag_name(&self, handle: WrapperHandle) -> Option<String> {
        let node = self.resolve(handle).ok()?;
        self.doc
            .node(node)
            .and_then(|n| n.tag_name())
            .map(|t| t.to_ascii_uppercase())
    }

    pub fn local_name(&self, handle: WrapperHandle) -> Option<String> {
        let node = self.resolve(handle).ok()?;
        self.doc
            .node(node)
            .and_then(|n| n.tag_name())
            .map(|t| t.to_string())
    }

    pub fn node_name(&self, handle: WrapperHandle) -> Option<String> {
        let node = self.resolve(handle).ok()?;
        let n = self.doc.node(node)?;
        Some(match &n.data {
            NodeData::Element(e) => e.tag_name.as_str().to_ascii_uppercase(),
            NodeData::Text(_) => "#text".to_string(),
            NodeData::Comment(_) => "#comment".to_string(),
            NodeData::Doctype { name, .. } => name.clone(),
            NodeData::DocumentFragment => "#document-fragment".to_string(),
            NodeData::ProcessingInstruction { target, .. } => target.clone(),
        })
    }

    pub fn node_value(&self, handle: WrapperHandle) -> Option<String> {
        let node = self.resolve(handle).ok()?;
        let n = self.doc.node(node)?;
        match &n.data {
            NodeData::Text(s) | NodeData::Comment(s) => Some(s.clone()),
            NodeData::ProcessingInstruction { data, .. } => Some(data.clone()),
            _ => None,
        }
    }

    pub fn set_node_value(
        &self,
        handle: WrapperHandle,
        value: &str,
    ) -> Result<u64, ScriptDomError> {
        let node = self.resolve(handle)?;
        let nt = self
            .doc
            .arena
            .node_type(node)
            .ok_or(ScriptDomError::StaleHandle(handle))?;
        match nt {
            NodeType::Text | NodeType::Comment | NodeType::ProcessingInstruction => {
                self.set_text_content(handle, value)
            }
            _ => Err(ScriptDomError::WrongNodeType),
        }
    }

    // ------------------------------------------------------------------
    // Tree mutations (journaled, &self)
    // ------------------------------------------------------------------

    fn is_ancestor(&self, ancestor: NodeId, mut node: NodeId) -> bool {
        loop {
            if node == ancestor {
                return true;
            }
            match self.doc.parent(node) {
                Some(p) => node = p,
                None => return false,
            }
        }
    }

    pub fn append_child(
        &self,
        parent: WrapperHandle,
        child: WrapperHandle,
    ) -> Result<u64, ScriptDomError> {
        let parent_node = self.resolve(parent)?;
        let child_node = self.resolve(child)?;
        if parent_node == child_node || self.is_ancestor(child_node, parent_node) {
            return Err(ScriptDomError::Dom(DomError::HierarchyRequest));
        }
        if let Some(old_parent) = self.doc.parent(child_node) {
            let old_handle = self
                .doc
                .ensure_wrapper_handle(old_parent)
                .ok_or(ScriptDomError::StaleHandle(child))?;
            let res = self.doc.enqueue_remove_child(old_handle, child);
            self.enqueue_result(res, child)?;
        }
        let res = self.doc.enqueue_append_child(parent, child);
        self.enqueue_result(res, parent)
    }

    pub fn insert_before(
        &self,
        parent: WrapperHandle,
        child: WrapperHandle,
        reference: Option<WrapperHandle>,
    ) -> Result<u64, ScriptDomError> {
        let parent_node = self.resolve(parent)?;
        let child_node = self.resolve(child)?;
        if parent_node == child_node || self.is_ancestor(child_node, parent_node) {
            return Err(ScriptDomError::Dom(DomError::HierarchyRequest));
        }
        if let Some(r) = reference {
            if r == child {
                return Ok(0);
            }
            self.resolve(r)?;
        }
        if let Some(old_parent) = self.doc.parent(child_node) {
            let old_handle = self
                .doc
                .ensure_wrapper_handle(old_parent)
                .ok_or(ScriptDomError::StaleHandle(child))?;
            let res = self.doc.enqueue_remove_child(old_handle, child);
            self.enqueue_result(res, child)?;
        }
        let res = self.doc.enqueue_insert_before(parent, child, reference);
        self.enqueue_result(res, parent)
    }

    pub fn remove_child(
        &self,
        parent: WrapperHandle,
        child: WrapperHandle,
    ) -> Result<u64, ScriptDomError> {
        let parent_node = self.resolve(parent)?;
        let child_node = self.resolve(child)?;
        if self.doc.parent(child_node) != Some(parent_node) {
            return Err(ScriptDomError::Dom(DomError::NotFound));
        }
        let res = self.doc.enqueue_remove_child(parent, child);
        self.enqueue_result(res, parent)
    }

    /// KYVELIX-W568A: journaled bulk detach (one op instead of N RemoveChild).
    pub fn clear_children(&self, parent: WrapperHandle) -> Result<u64, ScriptDomError> {
        self.resolve(parent)?;
        let res = self.doc.enqueue_clear_children(parent);
        self.enqueue_result(res, parent)
    }

    /// KYVELIX-W568A: bulk DOM `replaceChildren` for exclusive Document
    /// access (validates all handles up front; see `Document::replace_children`).
    pub fn replace_children(
        &mut self,
        parent: WrapperHandle,
        children: &[WrapperHandle],
    ) -> Result<(), ScriptDomError> {
        let doc = self.try_document_mut()?;
        let parent_node = doc
            .resolve_wrapper_handle(parent)
            .ok_or(ScriptDomError::StaleHandle(parent))?;
        let mut nodes = Vec::with_capacity(children.len());
        for &h in children {
            let n = doc
                .resolve_wrapper_handle(h)
                .ok_or(ScriptDomError::StaleHandle(h))?;
            nodes.push(n);
        }
        doc.replace_children(parent_node, &nodes)
            .map_err(ScriptDomError::Dom)
    }

    pub fn replace_child(
        &self,
        parent: WrapperHandle,
        new_child: WrapperHandle,
        old_child: WrapperHandle,
    ) -> Result<u64, ScriptDomError> {
        let parent_node = self.resolve(parent)?;
        let new_node = self.resolve(new_child)?;
        let old_node = self.resolve(old_child)?;
        if self.doc.parent(old_node) != Some(parent_node) {
            return Err(ScriptDomError::Dom(DomError::NotFound));
        }
        if new_node == old_node {
            return Ok(0);
        }
        if parent_node == new_node || self.is_ancestor(new_node, parent_node) {
            return Err(ScriptDomError::Dom(DomError::HierarchyRequest));
        }
        if let Some(old_parent) = self.doc.parent(new_node) {
            let old_handle = self
                .doc
                .ensure_wrapper_handle(old_parent)
                .ok_or(ScriptDomError::StaleHandle(new_child))?;
            let res = self.doc.enqueue_remove_child(old_handle, new_child);
            self.enqueue_result(res, new_child)?;
        }
        let res = self
            .doc
            .enqueue_insert_before(parent, new_child, Some(old_child));
        self.enqueue_result(res, parent)?;
        let res = self.doc.enqueue_remove_child(parent, old_child);
        self.enqueue_result(res, parent)
    }

    pub fn remove(&self, handle: WrapperHandle) -> Result<Option<u64>, ScriptDomError> {
        let node = self.resolve(handle)?;
        let Some(parent) = self.doc.parent(node) else {
            return Ok(None);
        };
        let parent_handle = self
            .doc
            .ensure_wrapper_handle(parent)
            .ok_or(ScriptDomError::StaleHandle(handle))?;
        let res = self.doc.enqueue_remove_child(parent_handle, handle);
        Ok(Some(self.enqueue_result(res, parent_handle)?))
    }

    // ------------------------------------------------------------------
    // Document basics
    // ------------------------------------------------------------------

    pub fn title(&self) -> String {
        if let Some(t) = self
            .doc
            .script_title
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return t;
        }
        if !self.doc.title.is_empty() {
            return self.doc.title.clone();
        }
        if let Some(head) = self.doc.head() {
            if let Some(children) = self.doc.children(head) {
                for &c in children {
                    if self.doc.node(c).and_then(|n| n.tag_name()) == Some("title") {
                        return self.doc.text_content(c);
                    }
                }
            }
        }
        String::new()
    }

    pub fn set_title(&self, title: &str) -> Result<(), ScriptDomError> {
        {
            let mut guard = self
                .doc
                .script_title
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *guard = Some(title.to_string());
            self.doc
                .script_title_pending
                .store(true, Ordering::Release);
        }
        Ok(())
    }

    pub fn ready_state(&self) -> &'static str {
        ReadyState::from_u8(
            self.doc
                .script_ready_state
                .load(Ordering::Relaxed),
        )
        .as_str()
    }

    pub fn set_ready_state(&self, state: ReadyState) {
        self.doc
            .script_ready_state
            .store(state.as_u8(), Ordering::Relaxed);
    }

    pub fn set_ready_state_str(&self, state: &str) -> bool {
        match ReadyState::from_str(state) {
            Some(s) => {
                self.set_ready_state(s);
                true
            }
            None => false,
        }
    }

    pub fn url(&self) -> String {
        self.doc
            .url
            .as_ref()
            .or_else(|| self.doc.base_url.as_ref())
            .map(|u| u.as_str().to_string())
            .unwrap_or_default()
    }

    pub fn base_url(&self) -> Option<String> {
        self.doc.base_url().map(|u| u.as_str().to_string())
    }

    pub fn set_url(&mut self, url: &str) -> Result<(), ScriptDomError> {
        let parsed = url::Url::parse(url)
            .map_err(|e| ScriptDomError::InvalidArgument(e.to_string()))?;
        let doc = self.try_document_mut()?;
        doc.url = Some(parsed);
        Ok(())
    }

    pub fn resolve_url(&self, href: &str) -> Option<String> {
        self.doc.resolve_url(href)
    }

    pub fn cookie(&self) -> String {
        let jar = self
            .doc
            .script_cookies
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut out = String::new();
        for (i, (name, value)) in jar.iter().enumerate() {
            if i > 0 {
                out.push_str("; ");
            }
            out.push_str(name);
            out.push('=');
            out.push_str(value);
        }
        out
    }

    pub fn set_cookie(&self, cookie: &str) -> Result<(), ScriptDomError> {
        let first = cookie.split(';').next().unwrap_or("").trim();
        let Some((name, value)) = first.split_once('=') else {
            return Err(ScriptDomError::InvalidArgument(
                "cookie must be name=value".to_string(),
            ));
        };
        let name = name.trim();
        if name.is_empty() {
            return Err(ScriptDomError::InvalidArgument(
                "cookie name is empty".to_string(),
            ));
        }
        let value = value.trim().to_string();
        let mut jar = self
            .doc
            .script_cookies
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = jar.iter_mut().find(|(n, _)| n == name) {
            entry.1 = value;
        } else {
            jar.push((name.to_string(), value));
        }
        Ok(())
    }

    pub fn clear_cookies(&self) {
        self.doc
            .script_cookies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

impl ScriptDom {
    // ------------------------------------------------------------------
    // Events
    // ------------------------------------------------------------------

    pub fn add_event_listener(
        &self,
        target: WrapperHandle,
        event_type: &str,
        listener: ScriptListenerFn,
        options: AddEventListenerOptions,
    ) -> Result<ListenerId, ScriptDomError> {
        self.add_event_listener_with_key(target, event_type, 0, listener, options)
    }

    /// Add a listener with a caller-provided identity key (e.g. JS function
    /// id). Adding the same `(target, type, key, capture)` twice is ignored
    /// and returns the existing `ListenerId` (DOM duplicate-listener rule).
    pub fn add_event_listener_with_key(
        &self,
        target: WrapperHandle,
        event_type: &str,
        key: u64,
        listener: ScriptListenerFn,
        options: AddEventListenerOptions,
    ) -> Result<ListenerId, ScriptDomError> {
        let node = self.resolve(target)?;
        let gen = self
            .doc
            .arena
            .slot_generation(node)
            .ok_or(ScriptDomError::StaleHandle(target))?;
        let mut reg = lock_events(&self.doc);
        Ok(reg.add(
            node,
            gen,
            event_type,
            key,
            options.capture,
            options.once,
            options.passive,
            false,
            listener,
        ))
    }

    pub fn remove_event_listener(
        &self,
        target: WrapperHandle,
        event_type: &str,
        listener_id: ListenerId,
    ) -> bool {
        let Ok(node) = self.resolve(target) else {
            return false;
        };
        let mut reg = lock_events(&self.doc);
        reg.remove_by_id_for(node, event_type, listener_id)
    }

    pub fn remove_event_listener_by_key(
        &self,
        target: WrapperHandle,
        event_type: &str,
        key: u64,
        capture: bool,
    ) -> bool {
        let Ok(node) = self.resolve(target) else {
            return false;
        };
        let mut reg = lock_events(&self.doc);
        reg.remove_by_key(node, event_type, key, capture)
    }

    pub fn remove_all_event_listeners(&self, target: WrapperHandle) -> usize {
        let Ok(node) = self.resolve(target) else {
            return 0;
        };
        let mut reg = lock_events(&self.doc);
        reg.remove_all_for_node(node)
    }

    pub fn listener_count(&self) -> usize {
        lock_events(&self.doc).listener_count()
    }

    pub fn prune_stale_listeners(&self) -> usize {
        let mut reg = lock_events(&self.doc);
        reg.prune_stale(&self.doc)
    }

    /// Set/clear an event handler property (`onclick`, `onload`, …).
    pub fn set_event_handler(
        &self,
        target: WrapperHandle,
        event_type: &str,
        handler: Option<ScriptListenerFn>,
    ) -> Result<Option<ListenerId>, ScriptDomError> {
        let node = self.resolve(target)?;
        let gen = self
            .doc
            .arena
            .slot_generation(node)
            .ok_or(ScriptDomError::StaleHandle(target))?;
        let mut reg = lock_events(&self.doc);
        Ok(reg.set_handler(node, gen, event_type, handler))
    }

    pub fn event_handler(
        &self,
        target: WrapperHandle,
        event_type: &str,
    ) -> Option<ListenerId> {
        let node = self.resolve(target).ok()?;
        lock_events(&self.doc).get_handler(node, event_type)
    }

    pub fn set_event_handler_property(
        &self,
        target: WrapperHandle,
        property: &str,
        handler: Option<ScriptListenerFn>,
    ) -> Result<Option<ListenerId>, ScriptDomError> {
        let event_type = handler_event_type(property);
        self.set_event_handler(target, &event_type, handler)
    }

    pub fn event_handler_property(
        &self,
        target: WrapperHandle,
        property: &str,
    ) -> Option<ListenerId> {
        let event_type = handler_event_type(property);
        self.event_handler(target, &event_type)
    }

    fn fire_listeners(
        &self,
        node: NodeId,
        event: &ScriptEvent,
        capture_filter: Option<bool>,
    ) {
        let Some(current_gen) = self.doc.arena.slot_generation(node) else {
            return;
        };
        let snapshot = {
            let reg = lock_events(&self.doc);
            reg.snapshot(node, event.type_(), capture_filter, current_gen)
        };
        for snap in snapshot {
            if event.immediate_propagation_stopped() {
                break;
            }
            if !snap.alive.load(Ordering::Relaxed) {
                continue;
            }
            if snap.once {
                let mut reg = lock_events(&self.doc);
                reg.remove_by_id_for(node, event.type_(), snap.id);
            }
            (snap.callback)(event);
        }
    }

    /// Dispatch an event: capture (root→parent) → target → bubble
    /// (parent→root). Returns `Ok(!default_prevented)` (DOM `dispatchEvent`
    /// return value). Detached nodes dispatch on themselves only; a
    /// non-composed event stops at a `SHADOW_HOST` boundary (stub).
    pub fn dispatch_event(
        &self,
        target: WrapperHandle,
        event: ScriptEvent,
    ) -> Result<bool, ScriptDomError> {
        let target_node = self.resolve(target)?;
        let mut path: Vec<NodeId> = Vec::new();
        let mut cur = Some(target_node);
        while let Some(n) = cur {
            path.push(n);
            if !event.composed()
                && self.doc.arena.flags(n).contains(NodeFlags::SHADOW_HOST)
            {
                break;
            }
            cur = self.doc.parent(n);
        }

        event.set_target(Some(target));

        // Capture phase: ancestors root -> parent (target excluded).
        event.set_phase(EventPhase::Capturing);
        for &node in path.iter().rev() {
            if node == target_node {
                continue;
            }
            if event.propagation_stopped() {
                break;
            }
            if let Some(h) = self.doc.ensure_wrapper_handle(node) {
                event.set_current_target(Some(h));
            }
            self.fire_listeners(node, &event, Some(true));
        }

        // At target: capture + bubble listeners in registration order.
        if !event.propagation_stopped() {
            event.set_phase(EventPhase::AtTarget);
            event.set_current_target(Some(target));
            self.fire_listeners(target_node, &event, None);
        }

        // Bubble phase: parent -> root, only if bubbles and not stopped.
        if event.bubbles() && !event.propagation_stopped() {
            event.set_phase(EventPhase::Bubbling);
            for &node in path.iter().skip(1) {
                if event.propagation_stopped() {
                    break;
                }
                if let Some(h) = self.doc.ensure_wrapper_handle(node) {
                    event.set_current_target(Some(h));
                }
                self.fire_listeners(node, &event, Some(false));
            }
        }

        event.set_phase(EventPhase::None);
        event.set_current_target(None);
        Ok(!event.default_prevented())
    }

    pub fn dispatch_event_simple(
        &self,
        target: WrapperHandle,
        event_type: &str,
        bubbles: bool,
        cancelable: bool,
    ) -> Result<bool, ScriptDomError> {
        self.dispatch_event(target, ScriptEvent::new(event_type, bubbles, cancelable))
    }

    // ------------------------------------------------------------------
    // MutationObserver hooks
    // ------------------------------------------------------------------

    pub fn observe_mutations(
        &self,
        target: WrapperHandle,
        options: MutationObserverInit,
    ) -> Result<ObserverId, ScriptDomError> {
        let node = self.resolve(target)?;
        let gen = self
            .doc
            .arena
            .slot_generation(node)
            .ok_or(ScriptDomError::StaleHandle(target))?;
        let id = {
            let mut reg = lock_observers(&self.doc);
            reg.add(node, gen, options)
        };
        self.doc
            .script_observer_count
            .fetch_add(1, Ordering::Relaxed);
        Ok(id)
    }

    pub fn disconnect_observer(&self, id: ObserverId) -> bool {
        let removed = {
            let mut reg = lock_observers(&self.doc);
            reg.remove(id)
        };
        if removed {
            self.doc
                .script_observer_count
                .fetch_sub(1, Ordering::Relaxed);
        }
        removed
    }

    pub fn take_mutation_records(&self, id: ObserverId) -> Vec<MutationRecord> {
        let mut reg = lock_observers(&self.doc);
        reg.take_records(id)
    }

    pub fn take_all_mutation_records(&self) -> Vec<(ObserverId, Vec<MutationRecord>)> {
        let mut reg = lock_observers(&self.doc);
        reg.take_all()
    }

    pub fn observer_count(&self) -> usize {
        self.doc
            .script_observer_count
            .load(Ordering::Relaxed)
    }

    pub fn clear_observers(&self) {
        lock_observers(&self.doc).clear();
        self.doc
            .script_observer_count
            .store(0, Ordering::Relaxed);
    }

    // ------------------------------------------------------------------
    // Custom element upgrade hooks (stub)
    // ------------------------------------------------------------------

    pub fn define_custom_element(
        &self,
        name: &str,
        definition: CustomElementDefinition,
    ) -> Result<(), ScriptDomError> {
        let mut reg = lock_custom(&self.doc);
        reg.define(name, definition)?;
        Ok(())
    }

    pub fn custom_element_definition(&self, name: &str) -> Option<CustomElementDefinition> {
        lock_custom(&self.doc).get(name).cloned()
    }

    pub fn enqueue_custom_element_upgrade(
        &self,
        handle: WrapperHandle,
        definition_name: &str,
    ) -> Result<(), ScriptDomError> {
        let node = self.resolve(handle)?;
        let mut reg = lock_custom(&self.doc);
        reg.enqueue_upgrade(node, definition_name.to_string());
        Ok(())
    }

    pub fn pending_custom_element_upgrades(&self) -> usize {
        lock_custom(&self.doc).pending_upgrade_count()
    }

    /// Process queued custom element upgrades (stub: sets CUSTOM_ELEMENT flag
    /// on elements whose tag has a registered definition). Requires exclusive
    /// `Document` access.
    pub fn process_custom_element_upgrades(&mut self) -> Result<usize, ScriptDomError> {
        let doc = self.try_document_mut()?;
        let queue = {
            let mut reg = lock_custom(doc);
            reg.take_upgrade_queue()
        };
        let n = queue.len();
        for (element, _name) in queue {
            let tag = doc
                .node(element)
                .and_then(|n| n.tag_name())
                .map(|s| s.to_string());
            let defined = match tag {
                Some(t) => lock_custom(doc).get(&t).is_some(),
                None => false,
            };
            if defined {
                let flags = doc.arena.flags(element);
                doc.arena
                    .set_flags(element, flags | NodeFlags::CUSTOM_ELEMENT);
            }
        }
        Ok(n)
    }
}

fn handler_event_type(property: &str) -> String {
    if let Some(rest) = property.strip_prefix("on") {
        if !rest.is_empty() {
            return rest.to_ascii_lowercase();
        }
    }
    property.to_ascii_lowercase()
}

fn apply_title(doc: &mut Document, title: &str) {
    let title_el = doc.head().and_then(|h| {
        doc.children(h).and_then(|c| {
            c.iter()
                .copied()
                .find(|&id| doc.node(id).and_then(|n| n.tag_name()) == Some("title"))
        })
    });
    doc.set_title(title);
    if let Some(t) = title_el {
        doc.set_text_content(t, title);
    }
}

fn fragment_children(frag: &Document) -> Result<Vec<NodeId>, ScriptDomError> {
    let html = frag
        .document_element()
        .ok_or(ScriptDomError::Dom(DomError::NotFound))?;
    let context = frag
        .children(html)
        .and_then(|c| c.first().copied())
        .ok_or(ScriptDomError::Dom(DomError::NotFound))?;
    Ok(frag
        .children(context)
        .map(|c| c.to_vec())
        .unwrap_or_default())
}

fn create_import_node(
    doc: &mut Document,
    src: &Document,
    src_id: NodeId,
) -> Result<NodeId, ScriptDomError> {
    let node = src
        .node(src_id)
        .ok_or(ScriptDomError::Dom(DomError::NotFound))?;
    match &node.data {
        NodeData::Element(elem) => {
            let id = doc.create_element_ns(&elem.tag_name, elem.namespace.as_deref());
            for attr in &elem.attrs {
                if let Some(n) = doc.arena.node_mut(id) {
                    n.set_attr_no_global(&attr.name, &attr.value);
                }
            }
            Ok(id)
        }
        NodeData::Text(s) => Ok(doc.create_text(s)),
        NodeData::Comment(s) => Ok(doc.create_comment(s)),
        NodeData::ProcessingInstruction { target, data } => {
            Ok(doc.create_processing_instruction(target, data))
        }
        NodeData::Doctype {
            name,
            public_id,
            system_id,
        } => Ok(doc.create_doctype(name, public_id, system_id)),
        NodeData::DocumentFragment => Ok(doc.create_fragment()),
    }
}

fn import_node_tree(
    doc: &mut Document,
    src: &Document,
    src_root: NodeId,
) -> Result<NodeId, ScriptDomError> {
    let root = create_import_node(doc, src, src_root)?;
    let mut stack: Vec<(NodeId, NodeId)> = vec![(src_root, root)];
    while let Some((s, d)) = stack.pop() {
        if let Some(content) = src.template_content(s) {
            let new_content = create_import_node(doc, src, content)?;
            doc.template_contents.insert(d, new_content);
            stack.push((content, new_content));
        }
        if let Some(children) = src.children(s) {
            for &c in children {
                let new_c = create_import_node(doc, src, c)?;
                doc.append_child(d, new_c)?;
                stack.push((c, new_c));
            }
        }
    }
    Ok(root)
}
