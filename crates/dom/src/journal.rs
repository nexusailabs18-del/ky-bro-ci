//! KYVELIX-W445A — interior-mutable mutation journal for the lazy DOM arena.
//!
//! Problem: cdp holds an `Arc<Document>` (read-only) after parse, while every
//! arena mutator (`set_attribute`, `append_child`, …) needs `&mut Document`.
//! Page-script mutations therefore could not be mirrored into the Rust arena.
//!
//! Solution: `Document.journal: MutationJournal` records **typed mutation
//! operations** keyed by generation-checked [`WrapperHandle`]s from `&Document`
//! (interior mutability via `Mutex<JournalInner>`). Later, when cdp owns an
//! exclusive `&mut Document` at a sync point, [`Document::journal_drain_apply`]
//! replays the journal in global sequence order through the **same** Document
//! mutators, reproducing identical DOM state (identity, sibling/child order,
//! detached nodes, mutation observer records, wrapper_version / style_version
//! bumps, inline-visibility cache invalidation and mutation_epoch).
//!
//! Properties:
//!
//! * **Generation safety**: handles are validated at enqueue (`resolve_wrapper_handle`)
//!   *and* at apply time. Stale handles / freed slots never alias a recycled
//!   node: lenient mode drops the op fail-closed (`DroppedStale` / `dropped_stale`);
//!   strict mode returns `Err(JournalError::StaleHandle)` at enqueue and records
//!   an `ApplyError` at drain.
//! * **Ordering**: every accepted entry carries a monotonically increasing
//!   global `seq`; per-node order is the subsequence of global order (see
//!   `last_seq_for`).
//! * **Bounded**: `JournalConfig { cap, backpressure, strict }` — `cap` bounds
//!   the pending buffer; `Backpressure::Reject` returns `Err(Full)` when full,
//!   `Backpressure::DropOldest` evicts the oldest entry and counts `evicted_total`.
//! * **Batching/dedup**: `enqueue_batch` takes one lock for an atomic batch;
//!   `BatchMode::Exact` preserves 1:1 call semantics, `BatchMode::Coalesce`
//!   merges adjacent same-key writes net-effect style where semantically safe
//!   (documented on `MutationOp::try_coalesce`).
//! * **Allocation**: the pending buffer is moved out on drain and restored
//!   with its capacity, so repeated enqueue/drain rounds plateau (no growth
//!   when idle; `pending_len`/`snapshot` allocate nothing).

use crate::document::{Document, DomError};
use crate::node::NodeId;
use crate::wrapper::WrapperHandle;
use smallvec::SmallVec;
use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

/// Default pending-operation cap (bounded memory; ~0.5–1 MB worst case).
pub const DEFAULT_JOURNAL_CAP: usize = 8192;

/// Bounded-buffer backpressure policy when `pending_len() >= cap`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backpressure {
    /// Reject the new op with `JournalError::Full { cap }` (default, lossless).
    Reject,
    /// Evict the oldest pending op and accept the new one (lossy; counted in
    /// `evicted_total` / `evicted` stat). Use only when a lost mutation is
    /// preferable to blocking/crashing a runaway page script.
    DropOldest,
}

impl Default for Backpressure {
    fn default() -> Self {
        Backpressure::Reject
    }
}

/// Journal configuration (`new()` uses `cap = DEFAULT_JOURNAL_CAP`,
/// `backpressure = Reject`, `strict = false`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalConfig {
    pub cap: usize,
    pub backpressure: Backpressure,
    /// Strict validation mode: stale handles error at enqueue and drain
    /// errors are recorded in `AppliedStats::errors`. Does not change the
    /// capacity backpressure policy.
    pub strict: bool,
}

impl Default for JournalConfig {
    fn default() -> Self {
        Self {
            cap: DEFAULT_JOURNAL_CAP,
            backpressure: Backpressure::Reject,
            strict: false,
        }
    }
}

/// DOM `classList` write action (token validation follows DOMTokenList:
/// empty / whitespace-containing tokens are rejected with `InvalidToken`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClassListAction {
    Add(String),
    Remove(String),
    Toggle { token: String, force: Option<bool> },
    Replace { old: String, new: String },
}

/// Inline `style` write action (CSSOM-lite declaration list).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StyleAction {
    SetProperty {
        property: String,
        value: String,
        priority: Option<String>,
    },
    RemoveProperty(String),
    SetCssText(String),
}

/// Typed journal operation keyed by generation-checked wrapper handles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutationOp {
    SetAttr {
        target: WrapperHandle,
        name: String,
        value: String,
    },
    RemoveAttr {
        target: WrapperHandle,
        name: String,
    },
    /// DOM `Node.textContent = text` setter.
    SetTextContent {
        target: WrapperHandle,
        text: String,
    },
    AppendChild {
        parent: WrapperHandle,
        child: WrapperHandle,
    },
    InsertBefore {
        parent: WrapperHandle,
        child: WrapperHandle,
        reference: Option<WrapperHandle>,
    },
    RemoveChild {
        parent: WrapperHandle,
        child: WrapperHandle,
    },
    /// KYVELIX-W568A: bulk detach of every child of `parent` (one journal
    /// op instead of N RemoveChild ops; O(children) on apply).
    ClearChildren {
        parent: WrapperHandle,
    },
    /// DOM `classList.add/remove/toggle/replace` (materialized as a `class`
    /// attribute write through `Document::set_attribute`/`remove_attribute`).
    ClassList {
        target: WrapperHandle,
        action: ClassListAction,
    },
    /// DOM `style.setProperty/removeProperty/cssText` (materialized as a
    /// `style` attribute write).
    Style {
        target: WrapperHandle,
        action: StyleAction,
    },
}

impl MutationOp {
    /// All handles referenced by the op (validated at enqueue and at apply).
    pub fn handles(&self) -> SmallVec<[WrapperHandle; 3]> {
        let mut v: SmallVec<[WrapperHandle; 3]> = SmallVec::new();
        match self {
            MutationOp::SetAttr { target, .. }
            | MutationOp::RemoveAttr { target, .. }
            | MutationOp::SetTextContent { target, .. }
            | MutationOp::ClassList { target, .. }
            | MutationOp::Style { target, .. } => v.push(*target),
            MutationOp::AppendChild { parent, child }
            | MutationOp::RemoveChild { parent, child } => {
                v.push(*parent);
                v.push(*child);
            }
            MutationOp::ClearChildren { parent } => v.push(*parent),
            MutationOp::InsertBefore {
                parent,
                child,
                reference,
            } => {
                v.push(*parent);
                v.push(*child);
                if let Some(r) = reference {
                    v.push(*r);
                }
            }
        }
        v
    }

    /// Primary target handle (for per-node ordering / diagnostics).
    pub fn target(&self) -> WrapperHandle {
        match self {
            MutationOp::SetAttr { target, .. }
            | MutationOp::RemoveAttr { target, .. }
            | MutationOp::SetTextContent { target, .. }
            | MutationOp::ClassList { target, .. }
            | MutationOp::Style { target, .. } => *target,
            MutationOp::AppendChild { parent, .. }
            | MutationOp::InsertBefore { parent, .. }
            | MutationOp::RemoveChild { parent, .. }
            | MutationOp::ClearChildren { parent } => *parent,
        }
    }

    /// Static validation (tokens / property names) — run at enqueue.
    pub fn validate(&self) -> Result<(), JournalError> {
        match self {
            MutationOp::ClassList { action, .. } => match action {
                ClassListAction::Add(t) | ClassListAction::Remove(t) => validate_class_token(t),
                ClassListAction::Toggle { token, .. } => validate_class_token(token),
                ClassListAction::Replace { old, new } => {
                    validate_class_token(old)?;
                    validate_class_token(new)
                }
            },
            MutationOp::Style { action, .. } => match action {
                StyleAction::SetProperty {
                    property,
                    priority,
                    ..
                } => {
                    validate_style_property(property)?;
                    if let Some(p) = priority {
                        if !p.is_empty() && !p.eq_ignore_ascii_case("important") {
                            return Err(JournalError::InvalidStyle(format!(
                                "invalid priority `{p}`"
                            )));
                        }
                    }
                    Ok(())
                }
                StyleAction::RemoveProperty(property) => validate_style_property(property),
                StyleAction::SetCssText(_) => Ok(()),
            },
            _ => Ok(()),
        }
    }

    /// Net-effect coalescing for `BatchMode::Coalesce` / `enqueue_coalesced`.
    /// Only adjacent operations whose merged form has the same **final DOM**
    /// are merged (intermediate observer records / version-bump counts of
    /// merged ops are intentionally collapsed; use `BatchMode::Exact` when
    /// those matter):
    /// * `SetAttr`/`RemoveAttr` on the same `(target, name)` -> last write;
    /// * consecutive `SetTextContent` on the same target -> last text;
    /// * consecutive `Style::SetProperty` on the same `(target, property)` ->
    ///   last value (including an empty value, which removes the property).
    pub fn try_coalesce(&self, next: &MutationOp) -> Option<MutationOp> {
        match (self, next) {
            (
                MutationOp::SetAttr {
                    target: t1,
                    name: n1,
                    ..
                }
                | MutationOp::RemoveAttr {
                    target: t1,
                    name: n1,
                },
                MutationOp::SetAttr {
                    target: t2,
                    name: n2,
                    value,
                },
            ) if t1 == t2 && n1 == n2 => Some(MutationOp::SetAttr {
                target: *t2,
                name: n2.clone(),
                value: value.clone(),
            }),
            (
                MutationOp::SetAttr {
                    target: t1,
                    name: n1,
                    ..
                }
                | MutationOp::RemoveAttr {
                    target: t1,
                    name: n1,
                },
                MutationOp::RemoveAttr {
                    target: t2,
                    name: n2,
                },
            ) if t1 == t2 && n1 == n2 => Some(MutationOp::RemoveAttr {
                target: *t2,
                name: n2.clone(),
            }),
            (
                MutationOp::SetTextContent { target: t1, .. },
                MutationOp::SetTextContent {
                    target: t2,
                    text,
                },
            ) if t1 == t2 => Some(MutationOp::SetTextContent {
                target: *t2,
                text: text.clone(),
            }),
            (
                MutationOp::Style {
                    target: t1,
                    action:
                        StyleAction::SetProperty {
                            property: p1, ..
                        },
                },
                MutationOp::Style {
                    target: t2,
                    action: StyleAction::SetProperty { property: p2, .. },
                },
            ) if t1 == t2 && p1.eq_ignore_ascii_case(p2) => Some(next.clone()),
            (
                MutationOp::Style {
                    target: t1,
                    action: StyleAction::SetProperty { property: p1, .. },
                },
                MutationOp::Style {
                    target: t2,
                    action: StyleAction::RemoveProperty(p2),
                },
            ) if t1 == t2 && p1.eq_ignore_ascii_case(p2) => Some(next.clone()),
            _ => None,
        }
    }
}

/// Enqueue errors (strict stale handle, bounded-buffer full, static invalid).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalError {
    /// Strict mode: a referenced handle does not resolve (released/freed/reused).
    StaleHandle(WrapperHandle),
    /// Bounded buffer full under `Backpressure::Reject`.
    Full { cap: usize },
    /// DOMTokenList token empty or containing ASCII whitespace.
    InvalidToken(String),
    /// Invalid CSS property name / priority.
    InvalidStyle(String),
}

impl fmt::Display for JournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JournalError::StaleHandle(h) => write!(
                f,
                "stale wrapper handle (slot={}, generation={})",
                h.slot(),
                h.generation()
            ),
            JournalError::Full { cap } => write!(f, "mutation journal full (cap={cap})"),
            JournalError::InvalidToken(t) => write!(f, "invalid class token `{t}`"),
            JournalError::InvalidStyle(m) => write!(f, "invalid style operation: {m}"),
        }
    }
}

impl std::error::Error for JournalError {}

/// Result of a successful enqueue call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueOutcome {
    /// Appended with this global sequence number (>= 1).
    Accepted { seq: u64 },
    /// Merged into the previous pending entry (coalescing mode); `seq` is the
    /// refreshed sequence of the merged entry.
    Coalesced { seq: u64 },
    /// Lenient mode: one or more handles were stale; nothing enqueued.
    DroppedStale,
}

impl EnqueueOutcome {
    pub fn seq(self) -> Option<u64> {
        match self {
            EnqueueOutcome::Accepted { seq } | EnqueueOutcome::Coalesced { seq } => Some(seq),
            EnqueueOutcome::DroppedStale => None,
        }
    }
}

/// Batching mode for `enqueue_batch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchMode {
    /// Preserve exactly one entry per op (same semantics as individual enqueues).
    Exact,
    /// Net-effect coalescing of adjacent compatible ops (see `MutationOp::try_coalesce`).
    Coalesce,
}

/// Summary of an `enqueue_batch` call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BatchOutcome {
    pub accepted: usize,
    pub coalesced: usize,
    pub dropped_stale: usize,
    pub evicted: usize,
    pub first_seq: Option<u64>,
    pub last_seq: Option<u64>,
}

/// Apply-time error record (strict mode populates `AppliedStats::errors`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyError {
    pub seq: u64,
    pub kind: ApplyErrorKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyErrorKind {
    StaleHandle(WrapperHandle),
    Dom(DomError),
}

impl fmt::Display for ApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            ApplyErrorKind::StaleHandle(h) => {
                write!(f, "seq {}: stale handle slot {} gen {}", self.seq, h.slot(), h.generation())
            }
            ApplyErrorKind::Dom(e) => write!(f, "seq {}: dom error: {e}", self.seq),
        }
    }
}

impl std::error::Error for ApplyError {}

/// Result of draining + applying the journal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppliedStats {
    /// Entries drained (including stale/failed ones).
    pub ops: usize,
    /// Successfully applied entries (including `noop`).
    pub applied: usize,
    /// Dropped because a handle no longer resolved at apply time.
    pub dropped_stale: usize,
    /// DOM mutation failed (e.g. `HierarchyRequest` on append of an attached node).
    pub failed: usize,
    /// Applied but semantically a no-op (classList/style unchanged).
    pub noop: usize,
    /// True when the journal was in strict validation mode (errors recorded).
    pub strict: bool,
    /// Per-op errors — populated only in strict mode.
    pub errors: Vec<ApplyError>,
    pub first_seq: u64,
    pub last_seq: u64,
    pub start_epoch: u32,
    pub end_epoch: u32,
}

impl AppliedStats {
    /// No stale drops, no failures and no strict errors.
    pub fn is_clean(&self) -> bool {
        self.dropped_stale == 0 && self.failed == 0 && self.errors.is_empty()
    }
}

/// Result of `discard_stale`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiscardStats {
    pub scanned: usize,
    pub removed_stale: usize,
    pub retained: usize,
}

/// Snapshot of cumulative journal diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JournalDiagnostics {
    pub pending: usize,
    /// Pending buffer capacity in entries (plateau diagnostics).
    pub capacity_entries: usize,
    pub cap: usize,
    pub next_seq: u64,
    pub enqueued_total: u64,
    pub coalesced_total: u64,
    pub applied_total: u64,
    pub dropped_stale_enqueue: u64,
    pub dropped_stale_apply: u64,
    pub discarded_stale: u64,
    pub evicted_total: u64,
    pub rejected_full: u64,
    pub failed_apply: u64,
    pub strict: bool,
    pub backpressure: Backpressure,
}

#[derive(Debug)]
struct JournalEntry {
    seq: u64,
    op: MutationOp,
}

#[derive(Debug)]
struct JournalInner {
    entries: VecDeque<JournalEntry>,
    next_seq: u64,
    cap: usize,
    backpressure: Backpressure,
    strict: bool,
    enqueued_total: u64,
    coalesced_total: u64,
    applied_total: u64,
    dropped_stale_enqueue: u64,
    dropped_stale_apply: u64,
    discarded_stale: u64,
    evicted_total: u64,
    rejected_full: u64,
    failed_apply: u64,
}

impl Default for JournalInner {
    fn default() -> Self {
        let cfg = JournalConfig::default();
        Self {
            entries: VecDeque::new(),
            next_seq: 0,
            cap: cfg.cap,
            backpressure: cfg.backpressure,
            strict: cfg.strict,
            enqueued_total: 0,
            coalesced_total: 0,
            applied_total: 0,
            dropped_stale_enqueue: 0,
            dropped_stale_apply: 0,
            discarded_stale: 0,
            evicted_total: 0,
            rejected_full: 0,
            failed_apply: 0,
        }
    }
}

impl JournalInner {
    fn record_stats(&mut self, stats: &AppliedStats) {
        self.applied_total += stats.applied as u64;
        self.dropped_stale_apply += stats.dropped_stale as u64;
        self.failed_apply += stats.failed as u64;
    }
}

/// Interior-mutable mutation journal (`Document.journal`).
#[derive(Debug)]
pub struct MutationJournal {
    inner: Mutex<JournalInner>,
    /// KYVELIX-W543A: lock-free "pending is non-empty" hint for hot
    /// `needs_drain` checks. Updated under `inner` lock on every transition.
    has_pending: AtomicBool,
}

impl Default for MutationJournal {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
fn lock_journal(j: &MutationJournal) -> MutexGuard<'_, JournalInner> {
    j.inner.lock().unwrap_or_else(|e| e.into_inner())
}

impl MutationJournal {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(JournalInner::default()),
            has_pending: AtomicBool::new(false),
        }
    }

    pub fn with_config(config: JournalConfig) -> Self {
        let inner = JournalInner {
            cap: config.cap.max(1),
            backpressure: config.backpressure,
            strict: config.strict,
            ..JournalInner::default()
        };
        Self {
            inner: Mutex::new(inner),
            has_pending: AtomicBool::new(false),
        }
    }

    /// KYVELIX-W543A: lock-free check for pending ops (`needs_drain` hot
    /// path). Acquire pairs with Release stores made under the journal lock.
    #[inline]
    pub fn has_pending(&self) -> bool {
        self.has_pending.load(Ordering::Acquire)
    }

    /// Update the pending hint; callers hold the journal lock (or `&mut self`).
    #[inline]
    fn store_pending_hint(&self, pending: bool) {
        self.has_pending.store(pending, Ordering::Release);
    }

    /// Crate helper for `Document::journal_drain_apply` which mutates
    /// `JournalInner::entries` under the lock directly.
    #[inline]
    pub(crate) fn set_pending_hint(&self, pending: bool) {
        self.store_pending_hint(pending);
    }

    pub fn config(&self) -> JournalConfig {
        let g = lock_journal(self);
        JournalConfig {
            cap: g.cap,
            backpressure: g.backpressure,
            strict: g.strict,
        }
    }

    pub fn set_strict(&self, strict: bool) {
        lock_journal(self).strict = strict;
    }

    pub fn is_strict(&self) -> bool {
        lock_journal(self).strict
    }

    /// Change the capacity cap (>= 1). Existing pending entries are kept;
    /// the new cap applies to subsequent enqueues.
    pub fn set_cap(&self, cap: usize) {
        lock_journal(self).cap = cap.max(1);
    }

    pub fn set_backpressure(&self, backpressure: Backpressure) {
        lock_journal(self).backpressure = backpressure;
    }

    pub fn cap(&self) -> usize {
        lock_journal(self).cap
    }

    /// Number of pending (not yet applied) operations.
    pub fn pending_len(&self) -> usize {
        lock_journal(self).entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending_len() == 0
    }

    /// Pending buffer capacity in entries (allocation plateau diagnostics).
    pub fn capacity_entries(&self) -> usize {
        lock_journal(self).entries.capacity()
    }

    /// Cumulative counters snapshot.
    pub fn snapshot(&self) -> JournalDiagnostics {
        let g = lock_journal(self);
        JournalDiagnostics {
            pending: g.entries.len(),
            capacity_entries: g.entries.capacity(),
            cap: g.cap,
            next_seq: g.next_seq,
            enqueued_total: g.enqueued_total,
            coalesced_total: g.coalesced_total,
            applied_total: g.applied_total,
            dropped_stale_enqueue: g.dropped_stale_enqueue,
            dropped_stale_apply: g.dropped_stale_apply,
            discarded_stale: g.discarded_stale,
            evicted_total: g.evicted_total,
            rejected_full: g.rejected_full,
            failed_apply: g.failed_apply,
            strict: g.strict,
            backpressure: g.backpressure,
        }
    }

    /// Highest pending global sequence for an op referencing `handle`, or
    /// `None`. Per-node order is the subsequence of global order, so this is
    /// the last pending op touching the node. O(pending) scan, no allocation.
    pub fn last_seq_for(&self, handle: WrapperHandle) -> Option<u64> {
        let g = lock_journal(self);
        for e in g.entries.iter().rev() {
            if e.op.handles().iter().any(|&h| h == handle) {
                return Some(e.seq);
            }
        }
        None
    }

    /// Global pending sequence range `(first, last)`, or `None` when empty.
    pub fn pending_seq_range(&self) -> Option<(u64, u64)> {
        let g = lock_journal(self);
        let first = g.entries.front()?.seq;
        let last = g.entries.back()?.seq;
        Some((first, last))
    }

    /// Discard all pending ops (e.g. on navigation / document reuse). Returns
    /// the number discarded; cumulative counters are kept (use `reset` via
    /// `Document::clear_retain_capacity` for a full reset).
    pub fn clear(&self) -> usize {
        let mut g = lock_journal(self);
        let n = g.entries.len();
        g.entries.clear();
        self.store_pending_hint(false);
        n
    }

    /// Full reset used by `Document::clear_retain_capacity`: empties entries
    /// (retaining buffer capacity) and zeroes sequence/counters.
    pub fn reset(&mut self) {
        let g = self.inner.get_mut().unwrap_or_else(|e| e.into_inner());
        g.entries.clear();
        self.has_pending.store(false, Ordering::Release);
        g.next_seq = 0;
        g.enqueued_total = 0;
        g.coalesced_total = 0;
        g.applied_total = 0;
        g.dropped_stale_enqueue = 0;
        g.dropped_stale_apply = 0;
        g.discarded_stale = 0;
        g.evicted_total = 0;
        g.rejected_full = 0;
        g.failed_apply = 0;
    }

    // -----------------------------------------------------------------
    // Enqueue (validates handles against `doc`; takes `&self` only)
    // -----------------------------------------------------------------

    fn enqueue_inner(
        &self,
        doc: &Document,
        op: MutationOp,
        coalesce: bool,
    ) -> Result<EnqueueOutcome, JournalError> {
        op.validate()?;
        // Validate every handle against the live document BEFORE locking the
        // journal (no nested wrapper-table + journal lock ordering).
        for h in op.handles() {
            if doc.resolve_wrapper_handle(h).is_none() {
                let strict = lock_journal(self).strict;
                if strict {
                    return Err(JournalError::StaleHandle(h));
                }
                let mut g = lock_journal(self);
                g.dropped_stale_enqueue += 1;
                return Ok(EnqueueOutcome::DroppedStale);
            }
        }
        let mut g = lock_journal(self);
        if coalesce {
            let merged = g.entries.back().and_then(|last| last.op.try_coalesce(&op));
            if let Some(merged) = merged {
                g.next_seq += 1;
                let seq = g.next_seq;
                if let Some(last) = g.entries.back_mut() {
                    last.op = merged;
                    last.seq = seq;
                }
                g.coalesced_total += 1;
                g.enqueued_total += 1;
                return Ok(EnqueueOutcome::Coalesced { seq });
            }
        }
        if g.entries.len() >= g.cap {
            match g.backpressure {
                Backpressure::Reject => {
                    g.rejected_full += 1;
                    return Err(JournalError::Full { cap: g.cap });
                }
                Backpressure::DropOldest => {
                    if g.entries.pop_front().is_some() {
                        g.evicted_total += 1;
                    }
                }
            }
        }
        g.next_seq += 1;
        let seq = g.next_seq;
        g.entries.push_back(JournalEntry { seq, op });
        self.store_pending_hint(true);
        g.enqueued_total += 1;
        Ok(EnqueueOutcome::Accepted { seq })
    }

    /// Generic enqueue (exact, no coalescing).
    pub fn enqueue(&self, doc: &Document, op: MutationOp) -> Result<EnqueueOutcome, JournalError> {
        self.enqueue_inner(doc, op, false)
    }

    /// Coalescing enqueue: merges into the pending tail when semantically
    /// safe (see `MutationOp::try_coalesce`).
    pub fn enqueue_coalesced(
        &self,
        doc: &Document,
        op: MutationOp,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.enqueue_inner(doc, op, true)
    }

    /// Atomic batch enqueue (one journal lock). Strict-mode stale handle =>
    /// `Err(StaleHandle)` and **no** op is appended; `Backpressure::Reject`
    /// with insufficient capacity => `Err(Full)` and no op appended (checked
    /// conservatively against `ops.len()`). Lenient mode skips stale ops and
    /// reports them in `BatchOutcome::dropped_stale`.
    pub fn enqueue_batch(
        &self,
        doc: &Document,
        ops: &[MutationOp],
        mode: BatchMode,
    ) -> Result<BatchOutcome, JournalError> {
        for op in ops {
            op.validate()?;
        }
        let strict = lock_journal(self).strict;
        let mut valid: Vec<MutationOp> = Vec::with_capacity(ops.len());
        let mut dropped_stale = 0usize;
        for op in ops {
            let mut stale: Option<WrapperHandle> = None;
            for h in op.handles() {
                if doc.resolve_wrapper_handle(h).is_none() {
                    stale = Some(h);
                    break;
                }
            }
            match stale {
                None => valid.push(op.clone()),
                Some(h) => {
                    if strict {
                        return Err(JournalError::StaleHandle(h));
                    }
                    dropped_stale += 1;
                }
            }
        }
        let mut g = lock_journal(self);
        if g.backpressure == Backpressure::Reject
            && g.entries.len().saturating_add(valid.len()) > g.cap
        {
            g.rejected_full += 1;
            return Err(JournalError::Full { cap: g.cap });
        }
        let mut out = BatchOutcome {
            dropped_stale,
            ..BatchOutcome::default()
        };
        for op in valid {
            if mode == BatchMode::Coalesce {
                let merged = g.entries.back().and_then(|last| last.op.try_coalesce(&op));
                if let Some(merged) = merged {
                    g.next_seq += 1;
                    let seq = g.next_seq;
                    if let Some(last) = g.entries.back_mut() {
                        last.op = merged;
                        last.seq = seq;
                    }
                    g.coalesced_total += 1;
                    g.enqueued_total += 1;
                    out.coalesced += 1;
                    out.last_seq = Some(seq);
                    if out.first_seq.is_none() {
                        out.first_seq = Some(seq);
                    }
                    continue;
                }
            }
            if g.entries.len() >= g.cap {
                // Only reachable under DropOldest (Reject pre-checked above).
                if g.entries.pop_front().is_some() {
                    g.evicted_total += 1;
                    out.evicted += 1;
                }
            }
            g.next_seq += 1;
            let seq = g.next_seq;
            g.entries.push_back(JournalEntry { seq, op });
            g.enqueued_total += 1;
            out.accepted += 1;
            out.last_seq = Some(seq);
            if out.first_seq.is_none() {
                out.first_seq = Some(seq);
            }
        }
        self.store_pending_hint(!g.entries.is_empty());
        Ok(out)
    }

    pub fn enqueue_set_attribute(
        &self,
        doc: &Document,
        target: WrapperHandle,
        name: &str,
        value: &str,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.enqueue(
            doc,
            MutationOp::SetAttr {
                target,
                name: name.to_string(),
                value: value.to_string(),
            },
        )
    }

    pub fn enqueue_remove_attribute(
        &self,
        doc: &Document,
        target: WrapperHandle,
        name: &str,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.enqueue(
            doc,
            MutationOp::RemoveAttr {
                target,
                name: name.to_string(),
            },
        )
    }

    pub fn enqueue_set_text_content(
        &self,
        doc: &Document,
        target: WrapperHandle,
        text: &str,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.enqueue(
            doc,
            MutationOp::SetTextContent {
                target,
                text: text.to_string(),
            },
        )
    }

    pub fn enqueue_append_child(
        &self,
        doc: &Document,
        parent: WrapperHandle,
        child: WrapperHandle,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.enqueue(doc, MutationOp::AppendChild { parent, child })
    }

    pub fn enqueue_insert_before(
        &self,
        doc: &Document,
        parent: WrapperHandle,
        child: WrapperHandle,
        reference: Option<WrapperHandle>,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.enqueue(
            doc,
            MutationOp::InsertBefore {
                parent,
                child,
                reference,
            },
        )
    }

    pub fn enqueue_remove_child(
        &self,
        doc: &Document,
        parent: WrapperHandle,
        child: WrapperHandle,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.enqueue(doc, MutationOp::RemoveChild { parent, child })
    }

    pub fn enqueue_clear_children(
        &self,
        doc: &Document,
        parent: WrapperHandle,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.enqueue(doc, MutationOp::ClearChildren { parent })
    }

    pub fn enqueue_class_list(
        &self,
        doc: &Document,
        target: WrapperHandle,
        action: ClassListAction,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.enqueue(doc, MutationOp::ClassList { target, action })
    }

    pub fn enqueue_style(
        &self,
        doc: &Document,
        target: WrapperHandle,
        action: StyleAction,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.enqueue(doc, MutationOp::Style { target, action })
    }

    // -----------------------------------------------------------------
    // Stale discard / drain
    // -----------------------------------------------------------------

    /// Remove pending ops that reference any handle which no longer resolves
    /// in `doc` (released handle, freed node, or recycled arena slot). Order
    /// of the retained entries is preserved. Fail-closed cleanup before a
    /// strict drain, or periodic GC.
    pub fn discard_stale(&self, doc: &Document) -> DiscardStats {
        let mut g = lock_journal(self);
        let scanned = g.entries.len();
        let mut removed = 0usize;
        g.entries.retain(|e| {
            let live = e
                .op
                .handles()
                .iter()
                .all(|&h| doc.resolve_wrapper_handle(h).is_some());
            if !live {
                removed += 1;
            }
            live
        });
        g.discarded_stale += removed as u64;
        self.store_pending_hint(!g.entries.is_empty());
        DiscardStats {
            scanned,
            removed_stale: removed,
            retained: g.entries.len(),
        }
    }

    /// Drain all pending ops and apply them deterministically to `doc`
    /// (in global sequence order). Each op runs fail-closed: ops with stale
    /// handles are skipped and counted; DOM errors are skipped and counted.
    /// Strict mode records per-op `ApplyError`s in `AppliedStats::errors`.
    pub fn drain_apply(&self, doc: &mut Document) -> AppliedStats {
        let (mut entries, strict) = {
            let mut g = lock_journal(self);
            if g.entries.is_empty() {
                self.store_pending_hint(false);
                let e = doc.mutation_epoch();
                return AppliedStats {
                    strict: g.strict,
                    start_epoch: e,
                    end_epoch: e,
                    ..AppliedStats::default()
                };
            }
            let entries = std::mem::take(&mut g.entries);
            self.store_pending_hint(false);
            (entries, g.strict)
        };
        let stats = apply_entries(doc, &mut entries, strict);
        {
            let mut g = lock_journal(self);
            g.entries = entries;
            self.store_pending_hint(!g.entries.is_empty());
            g.record_stats(&stats);
        }
        stats
    }

    /// Drain with an explicit strictness override (does not modify config).
    pub fn drain_apply_with_strict(&self, doc: &mut Document, strict: bool) -> AppliedStats {
        let mut entries = {
            let mut g = lock_journal(self);
            if g.entries.is_empty() {
                self.store_pending_hint(false);
                let e = doc.mutation_epoch();
                return AppliedStats {
                    strict,
                    start_epoch: e,
                    end_epoch: e,
                    ..AppliedStats::default()
                };
            }
            let entries = std::mem::take(&mut g.entries);
            self.store_pending_hint(false);
            entries
        };
        let stats = apply_entries(doc, &mut entries, strict);
        {
            let mut g = lock_journal(self);
            g.entries = entries;
            self.store_pending_hint(!g.entries.is_empty());
            g.record_stats(&stats);
        }
        stats
    }
}

/// `Document`-owned enqueue/drain convenience API (all enqueue methods take
/// `&self`; only `journal_drain_apply` needs `&mut`, the cdp sync point).
impl Document {
    /// Enqueue any typed op (validates handles against this document).
    pub fn enqueue_op(&self, op: MutationOp) -> Result<EnqueueOutcome, JournalError> {
        self.journal.enqueue(self, op)
    }

    pub fn enqueue_coalesced(&self, op: MutationOp) -> Result<EnqueueOutcome, JournalError> {
        self.journal.enqueue_coalesced(self, op)
    }

    pub fn enqueue_batch(
        &self,
        ops: &[MutationOp],
        mode: BatchMode,
    ) -> Result<BatchOutcome, JournalError> {
        self.journal.enqueue_batch(self, ops, mode)
    }

    pub fn enqueue_set_attribute(
        &self,
        target: WrapperHandle,
        name: &str,
        value: &str,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.journal.enqueue_set_attribute(self, target, name, value)
    }

    pub fn enqueue_remove_attribute(
        &self,
        target: WrapperHandle,
        name: &str,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.journal.enqueue_remove_attribute(self, target, name)
    }

    pub fn enqueue_set_text_content(
        &self,
        target: WrapperHandle,
        text: &str,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.journal.enqueue_set_text_content(self, target, text)
    }

    pub fn enqueue_append_child(
        &self,
        parent: WrapperHandle,
        child: WrapperHandle,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.journal.enqueue_append_child(self, parent, child)
    }

    pub fn enqueue_insert_before(
        &self,
        parent: WrapperHandle,
        child: WrapperHandle,
        reference: Option<WrapperHandle>,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.journal
            .enqueue_insert_before(self, parent, child, reference)
    }

    pub fn enqueue_remove_child(
        &self,
        parent: WrapperHandle,
        child: WrapperHandle,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.journal.enqueue_remove_child(self, parent, child)
    }

    pub fn enqueue_clear_children(
        &self,
        parent: WrapperHandle,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.journal.enqueue_clear_children(self, parent)
    }

    pub fn enqueue_class_list(
        &self,
        target: WrapperHandle,
        action: ClassListAction,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.journal.enqueue_class_list(self, target, action)
    }

    pub fn enqueue_style(
        &self,
        target: WrapperHandle,
        action: StyleAction,
    ) -> Result<EnqueueOutcome, JournalError> {
        self.journal.enqueue_style(self, target, action)
    }

    pub fn journal_pending_len(&self) -> usize {
        self.journal.pending_len()
    }

    pub fn journal_discard_stale(&self) -> DiscardStats {
        self.journal.discard_stale(self)
    }

    pub fn journal_snapshot(&self) -> JournalDiagnostics {
        self.journal.snapshot()
    }

    /// Drain + apply pending journal ops into this document (the cdp sync
    /// point: before extraction / CDP DOM reads / script boundaries).
    pub fn journal_drain_apply(&mut self) -> AppliedStats {
        let (mut entries, strict) = {
            let mut g = lock_journal(&self.journal);
            if g.entries.is_empty() {
                self.journal.set_pending_hint(false);
                let e = self.mutation_epoch;
                return AppliedStats {
                    strict: g.strict,
                    start_epoch: e,
                    end_epoch: e,
                    ..AppliedStats::default()
                };
            }
            let entries = std::mem::take(&mut g.entries);
            self.journal.set_pending_hint(false);
            (entries, g.strict)
        };
        let stats = apply_entries(self, &mut entries, strict);
        {
            let mut g = lock_journal(&self.journal);
            g.entries = entries;
            self.journal.set_pending_hint(!g.entries.is_empty());
            g.record_stats(&stats);
        }
        stats
    }
}

// ---------------------------------------------------------------------------
// Apply
// ---------------------------------------------------------------------------

fn apply_entries(
    doc: &mut Document,
    entries: &mut VecDeque<JournalEntry>,
    strict: bool,
) -> AppliedStats {
    let mut stats = AppliedStats {
        strict,
        start_epoch: doc.mutation_epoch(),
        ..AppliedStats::default()
    };
    while let Some(entry) = entries.pop_front() {
        let seq = entry.seq;
        if stats.ops == 0 {
            stats.first_seq = seq;
        }
        stats.last_seq = seq;
        stats.ops += 1;
        let op = entry.op;
        // Resolve all referenced handles at apply time (generation-checked).
        let mut resolved: SmallVec<[NodeId; 3]> = SmallVec::new();
        let mut stale: Option<WrapperHandle> = None;
        for h in op.handles() {
            match doc.resolve_wrapper_handle(h) {
                Some(id) => resolved.push(id),
                None => {
                    stale = Some(h);
                    break;
                }
            }
        }
        if let Some(h) = stale {
            stats.dropped_stale += 1;
            if strict {
                stats.errors.push(ApplyError {
                    seq,
                    kind: ApplyErrorKind::StaleHandle(h),
                });
            }
            continue;
        }
        let ok = match op {
            MutationOp::SetAttr { name, value, .. } => {
                let target = resolved[0];
                if doc.set_attribute(target, &name, &value) {
                    true
                } else {
                    record_dom_failure(&mut stats, strict, seq, DomError::NotFound);
                    false
                }
            }
            MutationOp::RemoveAttr { name, .. } => {
                let target = resolved[0];
                if doc.remove_attribute(target, &name) {
                    true
                } else {
                    record_dom_failure(&mut stats, strict, seq, DomError::NotFound);
                    false
                }
            }
            MutationOp::SetTextContent { text, .. } => {
                let target = resolved[0];
                if doc.set_text_content(target, &text) {
                    true
                } else {
                    record_dom_failure(&mut stats, strict, seq, DomError::NotFound);
                    false
                }
            }
            MutationOp::AppendChild { .. } => {
                match doc.append_child(resolved[0], resolved[1]) {
                    Ok(()) => true,
                    Err(e) => {
                        record_dom_failure(&mut stats, strict, seq, e);
                        false
                    }
                }
            }
            MutationOp::InsertBefore { .. } => {
                let reference = if resolved.len() > 2 {
                    Some(resolved[2])
                } else {
                    None
                };
                match doc.insert_before(resolved[0], resolved[1], reference) {
                    Ok(()) => true,
                    Err(e) => {
                        record_dom_failure(&mut stats, strict, seq, e);
                        false
                    }
                }
            }
            MutationOp::RemoveChild { .. } => match doc.remove_child(resolved[0], resolved[1]) {
                Ok(()) => true,
                Err(e) => {
                    record_dom_failure(&mut stats, strict, seq, e);
                    false
                }
            },
            MutationOp::ClearChildren { .. } => match doc.clear_children(resolved[0]) {
                Ok(_) => true,
                Err(e) => {
                    record_dom_failure(&mut stats, strict, seq, e);
                    false
                }
            },
            MutationOp::ClassList { action, .. } => {
                let target = resolved[0];
                let existing = existing_attr(doc, target, "class");
                match class_list_change(existing.as_deref(), &action) {
                    Ok(AttrChange::None) => {
                        stats.noop += 1;
                        true
                    }
                    Ok(AttrChange::Remove) => {
                        if doc.remove_attribute(target, "class") {
                            true
                        } else {
                            record_dom_failure(&mut stats, strict, seq, DomError::NotFound);
                            false
                        }
                    }
                    Ok(AttrChange::Set(v)) => {
                        if doc.set_attribute(target, "class", &v) {
                            true
                        } else {
                            record_dom_failure(&mut stats, strict, seq, DomError::NotFound);
                            false
                        }
                    }
                    Err(e) => {
                        // Static validation happened at enqueue; defensive.
                        stats.failed += 1;
                        if strict {
                            stats.errors.push(ApplyError {
                                seq,
                                kind: ApplyErrorKind::Dom(DomError::InvalidState),
                            });
                        }
                        let _ = e;
                        false
                    }
                }
            }
            MutationOp::Style { action, .. } => {
                let target = resolved[0];
                let existing = existing_attr(doc, target, "style");
                match style_change(existing.as_deref(), &action) {
                    Ok(AttrChange::None) => {
                        stats.noop += 1;
                        true
                    }
                    Ok(AttrChange::Remove) => {
                        if doc.remove_attribute(target, "style") {
                            true
                        } else {
                            record_dom_failure(&mut stats, strict, seq, DomError::NotFound);
                            false
                        }
                    }
                    Ok(AttrChange::Set(v)) => {
                        if doc.set_attribute(target, "style", &v) {
                            true
                        } else {
                            record_dom_failure(&mut stats, strict, seq, DomError::NotFound);
                            false
                        }
                    }
                    Err(_) => {
                        stats.failed += 1;
                        if strict {
                            stats.errors.push(ApplyError {
                                seq,
                                kind: ApplyErrorKind::Dom(DomError::InvalidState),
                            });
                        }
                        false
                    }
                }
            }
        };
        if ok {
            stats.applied += 1;
        }
    }
    stats.end_epoch = doc.mutation_epoch();
    stats
}

fn record_dom_failure(stats: &mut AppliedStats, strict: bool, seq: u64, e: DomError) {
    stats.failed += 1;
    if strict {
        stats.errors.push(ApplyError {
            seq,
            kind: ApplyErrorKind::Dom(e),
        });
    }
}

fn existing_attr(doc: &Document, node: NodeId, name: &str) -> Option<String> {
    doc.node(node)
        .and_then(|n| n.get_attr(name))
        .map(|s| s.to_string())
}

// ---------------------------------------------------------------------------
// classList / style transformation helpers (shared with equivalence tests)
// ---------------------------------------------------------------------------

/// Result of transforming an attribute value: leave it untouched, remove the
/// attribute, or set it to the new serialized value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttrChange {
    None,
    Remove,
    Set(String),
}

fn validate_class_token(token: &str) -> Result<(), JournalError> {
    if token.is_empty() || token.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(JournalError::InvalidToken(token.to_string()));
    }
    Ok(())
}

fn validate_style_property(property: &str) -> Result<(), JournalError> {
    let p = property.trim();
    if p.is_empty()
        || p.bytes().any(|b| {
            b.is_ascii_whitespace() || matches!(b, b':' | b';' | b'{' | b'}')
        })
    {
        return Err(JournalError::InvalidStyle(format!(
            "invalid property name `{property}`"
        )));
    }
    Ok(())
}

fn class_tokens(existing: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(s) = existing {
        for t in s.split_whitespace() {
            if !out.iter().any(|x| x == t) {
                out.push(t.to_string());
            }
        }
    }
    out
}

fn serialize_class(tokens: &[String]) -> AttrChange {
    if tokens.is_empty() {
        AttrChange::Remove
    } else {
        AttrChange::Set(tokens.join(" "))
    }
}

/// Compute the `class` attribute change for a `classList` action (DOMTokenList
/// ordered-set semantics, normalized single-space serialization, attribute
/// removed when the set becomes empty; semantically a no-op returns `None`).
pub fn class_list_change(
    existing: Option<&str>,
    action: &ClassListAction,
) -> Result<AttrChange, JournalError> {
    match action {
        ClassListAction::Add(t) => {
            validate_class_token(t)?;
            let mut tokens = class_tokens(existing);
            if tokens.iter().any(|x| x == t) {
                return Ok(AttrChange::None);
            }
            tokens.push(t.clone());
            Ok(serialize_class(&tokens))
        }
        ClassListAction::Remove(t) => {
            validate_class_token(t)?;
            let mut tokens = class_tokens(existing);
            let before = tokens.len();
            tokens.retain(|x| x != t);
            if tokens.len() == before {
                return Ok(AttrChange::None);
            }
            Ok(serialize_class(&tokens))
        }
        ClassListAction::Toggle { token, force } => {
            validate_class_token(token)?;
            let mut tokens = class_tokens(existing);
            let present = tokens.iter().any(|x| x == token);
            let want = force.unwrap_or(!present);
            if want == present {
                return Ok(AttrChange::None);
            }
            if want {
                tokens.push(token.clone());
            } else {
                tokens.retain(|x| x != token);
            }
            Ok(serialize_class(&tokens))
        }
        ClassListAction::Replace { old, new } => {
            validate_class_token(old)?;
            validate_class_token(new)?;
            let mut tokens = class_tokens(existing);
            let Some(pos) = tokens.iter().position(|x| x == old) else {
                return Ok(AttrChange::None);
            };
            if old == new {
                return Ok(AttrChange::None);
            }
            if tokens.iter().any(|x| x == new) {
                // new already present: drop old (ordered set semantics).
                tokens.remove(pos);
            } else {
                tokens[pos] = new.clone();
            }
            Ok(serialize_class(&tokens))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StyleDecl {
    name: String,
    value: String,
    important: bool,
}

fn parse_style_decls(s: &str) -> Vec<StyleDecl> {
    let b = s.as_bytes();
    let mut out: Vec<StyleDecl> = Vec::new();
    let mut seg_start = 0usize;
    let mut quote: Option<u8> = None;
    let mut esc = false;
    let mut paren: i32 = 0;
    let mut i = 0usize;
    let push_seg = |seg: &str, out: &mut Vec<StyleDecl>| {
        let Some(colon) = seg.find(':') else {
            return;
        };
        let name = seg[..colon].trim().to_ascii_lowercase();
        if name.is_empty() {
            return;
        }
        let mut value = seg[colon + 1..].trim().to_string();
        let mut important = false;
        // Detect a trailing `!important` (case-insensitive, optional spaces
        // between `!` and `important`).
        if let Some(bang) = value.rfind('!') {
            let tail = value[bang + 1..].trim();
            if tail.eq_ignore_ascii_case("important") {
                important = true;
                value = value[..bang].trim_end().to_string();
            }
        }
        if value.is_empty() && !important {
            return;
        }
        // Last declaration for a property wins (keep the first position).
        if let Some(existing) = out.iter_mut().find(|d| d.name == name) {
            existing.value = value;
            existing.important = important;
        } else {
            out.push(StyleDecl {
                name,
                value,
                important,
            });
        }
    };
    while i < b.len() {
        let c = b[i];
        if esc {
            esc = false;
            i += 1;
            continue;
        }
        if let Some(q) = quote {
            if c == b'\\' {
                esc = true;
            } else if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => quote = Some(c),
            b'\\' => esc = true,
            b'(' => paren += 1,
            b')' => {
                if paren > 0 {
                    paren -= 1;
                }
            }
            b';' if paren == 0 => {
                push_seg(&s[seg_start..i], &mut out);
                seg_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if seg_start < b.len() {
        push_seg(&s[seg_start..], &mut out);
    }
    out
}

fn serialize_style_decls(decls: &[StyleDecl]) -> String {
    let mut out = String::new();
    for (i, d) in decls.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&d.name);
        out.push_str(": ");
        out.push_str(&d.value);
        if d.important {
            out.push_str(" !important");
        }
        out.push(';');
    }
    out
}

fn style_result(decls: &[StyleDecl]) -> AttrChange {
    if decls.is_empty() {
        AttrChange::Remove
    } else {
        AttrChange::Set(serialize_style_decls(decls))
    }
}

/// Compute the `style` attribute change for a CSSOM-lite style action.
/// Declaration parsing tolerates quotes/parentheses/`!important`; values are
/// re-serialized canonically (`name: value;` joined by spaces) and an empty
/// declaration list removes the attribute.
pub fn style_change(
    existing: Option<&str>,
    action: &StyleAction,
) -> Result<AttrChange, JournalError> {
    match action {
        StyleAction::SetProperty {
            property,
            value,
            priority,
        } => {
            validate_style_property(property)?;
            let name = property.trim().to_ascii_lowercase();
            let important = priority
                .as_deref()
                .map(|p| p.eq_ignore_ascii_case("important"))
                .unwrap_or(false);
            let mut decls = parse_style_decls(existing.unwrap_or(""));
            let val = value.trim();
            if val.is_empty() {
                let before = decls.len();
                decls.retain(|d| d.name != name);
                if decls.len() == before {
                    return Ok(AttrChange::None);
                }
                return Ok(style_result(&decls));
            }
            if let Some(d) = decls.iter_mut().find(|d| d.name == name) {
                d.value = val.to_string();
                d.important = important;
            } else {
                decls.push(StyleDecl {
                    name,
                    value: val.to_string(),
                    important,
                });
            }
            Ok(style_result(&decls))
        }
        StyleAction::RemoveProperty(property) => {
            validate_style_property(property)?;
            let name = property.trim().to_ascii_lowercase();
            let mut decls = parse_style_decls(existing.unwrap_or(""));
            let before = decls.len();
            decls.retain(|d| d.name != name);
            if decls.len() == before {
                return Ok(AttrChange::None);
            }
            Ok(style_result(&decls))
        }
        StyleAction::SetCssText(css) => {
            let decls = parse_style_decls(css);
            if decls.is_empty() && existing.is_none() {
                return Ok(AttrChange::None);
            }
            Ok(style_result(&decls))
        }
    }
}

/// KYVELIX-W466A: read a single inline style property value (CSSOM-lite
/// declaration parser shared with `style_change`). Returns `None` when the
/// property is absent or the declaration list is empty.
pub fn style_get_property(existing: Option<&str>, property: &str) -> Option<String> {
    let name = property.trim().to_ascii_lowercase();
    if name.is_empty() {
        return None;
    }
    parse_style_decls(existing.unwrap_or(""))
        .into_iter()
        .find(|d| d.name == name)
        .map(|d| d.value)
}

/// KYVELIX-W466A: canonical serialized inline style text (`name: value;`).
pub fn style_css_text(existing: Option<&str>) -> String {
    serialize_style_decls(&parse_style_decls(existing.unwrap_or("")))
}
