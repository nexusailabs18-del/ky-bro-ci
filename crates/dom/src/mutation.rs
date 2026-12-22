use crate::document::Document;
use crate::node::NodeId;
use smallvec::SmallVec;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub enum MutationType {
    ChildList,
    Attributes,
    CharacterData,
    Subtree,
}

#[derive(Debug, Clone)]
pub struct MutationRecord {
    pub mutation_type: MutationType,
    pub target: NodeId,
    pub added_nodes: SmallVec<[NodeId; 4]>,
    pub removed_nodes: SmallVec<[NodeId; 4]>,
    pub previous_sibling: Option<NodeId>,
    pub next_sibling: Option<NodeId>,
    /// KYVELIX-W520A: shared immutable strings so cloning a record for each
    /// matching observer is allocation-free (refcount bump only).
    pub attribute_name: Option<Arc<str>>,
    pub attribute_namespace: Option<Arc<str>>,
    pub old_value: Option<Arc<str>>,
}

#[derive(Debug)]
pub struct MutationObserver {
    pub target: NodeId,
    pub options: MutationObserverInit,
    pub records: Vec<MutationRecord>,
}

/// KYVELIX-W520A: legacy observer list with a dirty flag. `mutation_observers`
/// is a public field that callers may push to / retarget directly; any
/// mutable access through `DerefMut` marks the target index dirty so
/// `queue_mutation` can rebuild it in O(1) check instead of comparing every
/// observer target on every mutation. Internal record enqueueing uses
/// `entries_mut()` so it does not dirty the index.
#[derive(Debug, Default)]
pub struct MutationObserverList {
    entries: Vec<MutationObserver>,
    dirty: bool,
}

impl MutationObserverList {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }
    pub fn clear_dirty(&mut self) {
        self.dirty = false;
    }
    pub(crate) fn entries(&self) -> &Vec<MutationObserver> {
        &self.entries
    }
    pub(crate) fn entries_mut(&mut self) -> &mut Vec<MutationObserver> {
        &mut self.entries
    }
}

impl Deref for MutationObserverList {
    type Target = Vec<MutationObserver>;
    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl DerefMut for MutationObserverList {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.dirty = true;
        &mut self.entries
    }
}

impl<'a> IntoIterator for &'a MutationObserverList {
    type Item = &'a MutationObserver;
    type IntoIter = std::slice::Iter<'a, MutationObserver>;
    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter()
    }
}

impl<'a> IntoIterator for &'a mut MutationObserverList {
    type Item = &'a mut MutationObserver;
    type IntoIter = std::slice::IterMut<'a, MutationObserver>;
    fn into_iter(self) -> Self::IntoIter {
        self.dirty = true;
        self.entries.iter_mut()
    }
}

impl IntoIterator for MutationObserverList {
    type Item = MutationObserver;
    type IntoIter = std::vec::IntoIter<MutationObserver>;
    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

#[derive(Debug, Clone, Default)]
pub struct MutationObserverInit {
    pub child_list: bool,
    pub attributes: bool,
    pub character_data: bool,
    pub subtree: bool,
    pub attribute_old_value: bool,
    pub character_data_old_value: bool,
    pub attribute_filter: Option<Vec<String>>,
}

impl MutationObserver {
    pub fn new(target: NodeId, options: MutationObserverInit) -> Self {
        Self { target, options, records: Vec::new() }
    }

    pub fn take_records(&mut self) -> Vec<MutationRecord> {
        std::mem::take(&mut self.records)
    }

    pub fn enqueue(&mut self, record: MutationRecord) {
        push_record_bounded(&mut self.records, record);
    }
}

/// KYVELIX-W503A: hard cap on queued MutationRecords per observer. When the
/// queue reaches the cap the oldest half is dropped (amortized O(1)) so a
/// mutation flood cannot grow memory without bound.
pub const MAX_OBSERVER_RECORDS: usize = 1024;

pub(crate) fn push_record_bounded(records: &mut Vec<MutationRecord>, record: MutationRecord) {
    if records.len() >= MAX_OBSERVER_RECORDS {
        let drop_n = MAX_OBSERVER_RECORDS / 2;
        records.drain(..drop_n);
    }
    records.push(record);
}

fn rebuild_observer_index(doc: &mut Document) {
    doc.observer_index.clear();
    doc.observer_index_targets.clear();
    for (i, o) in doc.mutation_observers.entries().iter().enumerate() {
        doc.observer_index.entry(o.target).or_default().push(i);
        doc.observer_index_targets.push(o.target);
    }
    doc.observer_index_len = doc.mutation_observers.len();
    doc.mutation_observers.clear_dirty();
}

pub fn queue_mutation(doc: &mut Document, record: MutationRecord) {
    // KYVELIX-W520A: script observers first (borrow the record), then legacy
    // observers; the last matched legacy observer receives the record by
    // move so single-observer dispatch performs zero record clones.
    if doc
        .script_observer_count
        .load(std::sync::atomic::Ordering::Relaxed)
        > 0
    {
        crate::script_dom::queue_script_mutation(doc, &record);
    }
    // KYVELIX-W503A: indexed dispatch. Walk the record target's ancestor
    // chain once (O(depth)) and look up observers registered at each node
    // (O(depth + matches)) instead of testing every observer with an
    // O(depth) is_descendant walk (O(observers * depth)).
    if !doc.mutation_observers.is_empty() {
        // KYVELIX-W520A: O(1) dirty check (any mutable access through the
        // public list marks it dirty); length checks remain as a safety net.
        if doc.mutation_observers.is_dirty()
            || doc.observer_index_len != doc.mutation_observers.len()
            || doc.observer_index_targets.len() != doc.mutation_observers.len()
        {
            rebuild_observer_index(doc);
        }
        let mut chain: SmallVec<[NodeId; 16]> = SmallVec::new();
        let mut cur = Some(record.target);
        while let Some(n) = cur {
            chain.push(n);
            cur = doc.parent(n);
        }
        let mut matched: SmallVec<[usize; 8]> = SmallVec::new();
        for (depth, &node) in chain.iter().enumerate() {
            if let Some(idxs) = doc.observer_index.get(&node) {
                for &i in idxs {
                    let obs = &doc.mutation_observers[i];
                    if depth > 0 && !obs.options.subtree {
                        continue;
                    }
                    let ok = match &record.mutation_type {
                        MutationType::ChildList => obs.options.child_list,
                        MutationType::Attributes => obs.options.attributes,
                        MutationType::CharacterData => obs.options.character_data,
                        MutationType::Subtree => obs.options.subtree,
                    };
                    if ok {
                        matched.push(i);
                    }
                }
            }
        }
        let n = matched.len();
        if n > 0 {
            let mut rec = Some(record);
            for (k, i) in matched.into_iter().enumerate() {
                if k + 1 == n {
                    doc.mutation_observers.entries_mut()[i].enqueue(rec.take().unwrap());
                } else {
                    doc.mutation_observers.entries_mut()[i]
                        .enqueue(rec.as_ref().unwrap().clone());
                }
            }
        }
    }
}
