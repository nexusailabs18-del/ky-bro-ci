//! KYVELIX-W485A — engine-agnostic host-fn adapter for the lazy Rust DOM.
//!
//! `DomHostAdapter` is the single seam cdp/jsrt host functions call. It maps
//! the W424A `DomWrapperBridge` host-fn operations plus the W466A/W480A
//! script-DOM operations onto [`ScriptDom`]/[`Document`] methods. Inputs and
//! outputs are compact binary payloads (W430A frame format, `uvarint`/`str`/
//! handle encoding) — no JSON per node, no engine types, no JS references.
//!
//! * Reads and journaled mutations go through `&self` (`dispatch`).
//! * Exclusive operations (createElement/createTextNode/innerHTML/outerHTML/
//!   drain/direct attr mutators) are handled by the same `dispatch` entry
//!   point: the adapter owns `Mutex<ScriptDom>`, so it can obtain `&mut
//!   ScriptDom` and call `Arc::get_mut` when the adapter holds the only
//!   `Arc<Document>` clone. If cdp keeps another `Arc<Document>` clone alive,
//!   those ops return [`DomStatus::SharedDocument`] (fail closed).
//! * Event listeners are registered with a caller-provided integer `key`
//!   (JS function id). Dispatch invokes the cdp-supplied
//!   [`DomEventCallback`] with `(key, &ScriptEvent)`.
//!
//! ## Request payload encoding
//!
//! All integers are `uvarint` unless noted. Strings are `uvarint len` + UTF-8.
//! Handles use the W430A encoding: `uvarint(slot+1)`, `uvarint(generation)`;
//! a single `0` byte means "no handle". Optional strings are `u8 present` +
//! `str` (empty when absent). Optional handles are the handle encoding with
//! `0` = none.
//!
//! ## Reply frames
//!
//! Replies use the W430A frame header (`"KP"`, version, kind, epoch) and the
//! existing `Node`/`NodeBatch`/`Attr`/`MutationAck`/`Handle`/`HandleList`/
//! `Text`/`Extraction` kinds, plus `Bool` (u8), `Number` (uvarint), `String`
//! (u8 present + str), `Status` (u8 ok + uvarint detail) and `NodeId`
//! (u8 present + uvarint node). On error `out` is cleared and a non-`Ok`
//! [`DomStatus`] is returned.

use crate::document::Document;
use crate::extract::ExtractionOptions;
use crate::journal::AppliedStats;
use crate::node::NodeId;
use crate::payload::{
    begin_frame, put_handle, put_str, put_uvarint, PayloadKind, RECORD_ATTRS,
};
use crate::script_dom::{
    AddEventListenerOptions, ListenerId, ScriptDom, ScriptDomError, ScriptEvent, ScriptListenerFn,
};
use crate::wrapper::WrapperHandle;
use std::sync::{Arc, Mutex};

/// Status / error code returned by [`DomHostAdapter::dispatch`].
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DomStatus {
    Ok = 0,
    StaleHandle = -1,
    InvalidOp = -2,
    InvalidPayload = -3,
    WrongNodeType = -4,
    NotFound = -5,
    HierarchyRequest = -6,
    SelectorError = -7,
    JournalError = -8,
    SharedDocument = -9,
    InvalidArgument = -10,
    DomError = -11,
    CustomElement = -12,
    JournalFull = -13,
    InvalidToken = -14,
    InvalidStyle = -15,
}

impl DomStatus {
    pub fn is_ok(self) -> bool {
        self == DomStatus::Ok
    }
    pub fn code(self) -> i32 {
        self as i32
    }
}

impl From<ScriptDomError> for DomStatus {
    fn from(e: ScriptDomError) -> Self {
        match e {
            ScriptDomError::StaleHandle(_) => DomStatus::StaleHandle,
            ScriptDomError::WrongNodeType => DomStatus::WrongNodeType,
            ScriptDomError::SharedDocument => DomStatus::SharedDocument,
            ScriptDomError::Dom(crate::document::DomError::NotFound) => DomStatus::NotFound,
            ScriptDomError::Dom(crate::document::DomError::HierarchyRequest) => {
                DomStatus::HierarchyRequest
            }
            ScriptDomError::Dom(_) => DomStatus::DomError,
            ScriptDomError::Selector(_) => DomStatus::SelectorError,
            ScriptDomError::Journal(crate::journal::JournalError::StaleHandle(_)) => {
                DomStatus::StaleHandle
            }
            ScriptDomError::Journal(crate::journal::JournalError::Full { .. }) => {
                DomStatus::JournalFull
            }
            ScriptDomError::Journal(crate::journal::JournalError::InvalidToken(_)) => {
                DomStatus::InvalidToken
            }
            ScriptDomError::Journal(crate::journal::JournalError::InvalidStyle(_)) => {
                DomStatus::InvalidStyle
            }
            ScriptDomError::InvalidArgument(_) => DomStatus::InvalidArgument,
            ScriptDomError::CustomElement(_) => DomStatus::CustomElement,
        }
    }
}

/// Operation codes for [`DomHostAdapter::dispatch`].
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DomOp {
    // W424A bridge read ops
    Ensure = 1,
    Resolve = 2,
    Release = 3,
    Prune = 4,
    Live = 5,
    Version = 6,
    NodeType = 7,
    Tag = 8,
    Attr = 9,
    Attrs = 10,
    Text = 11,
    Parent = 12,
    FirstChild = 13,
    LastChild = 14,
    NextSibling = 15,
    PrevSibling = 16,
    Children = 17,
    Select = 18,
    Bulk = 19,
    Root = 20,
    WrapMetadata = 21,
    Subtree = 22,
    // journal mutations (&self)
    SetAttr = 30,
    RemoveAttr = 31,
    SetTextContent = 32,
    SetInnerText = 33,
    SetNodeValue = 34,
    ClassListAdd = 35,
    ClassListRemove = 36,
    ClassListToggle = 37,
    ClassListReplace = 38,
    ClassListContains = 39,
    ClassListValue = 40,
    SetClassListValue = 41,
    ClassListLength = 42,
    ClassListItem = 43,
    StyleSetProperty = 44,
    StyleRemoveProperty = 45,
    StyleGetProperty = 46,
    StyleSetCssText = 47,
    StyleGetCssText = 48,
    AppendChild = 49,
    InsertBefore = 50,
    RemoveChild = 51,
    ReplaceChild = 52,
    Remove = 53,
    /// KYVELIX-W568A: bulk detach of all children (O(children)).
    ClearChildren = 54,
    // exclusive ops (need unique Arc<Document>)
    CreateElement = 60,
    CreateElementNs = 61,
    CreateTextNode = 62,
    CreateComment = 63,
    CreateDocumentFragment = 64,
    SetInnerHtml = 65,
    SetOuterHtml = 66,
    SetUrl = 67,
    SetAttrDirect = 68,
    RemoveAttrDirect = 69,
    // content reads
    InnerHtml = 70,
    OuterHtml = 71,
    InnerText = 72,
    NodeName = 73,
    NodeValue = 74,
    LocalName = 75,
    // events
    AddEventListener = 80,
    RemoveEventListener = 81,
    RemoveEventListenerByKey = 82,
    RemoveAllEventListeners = 83,
    DispatchEvent = 84,
    SetEventHandler = 85,
    ListenerCount = 86,
    PruneStaleListeners = 87,
    // document basics
    Title = 90,
    SetTitle = 91,
    ReadyState = 92,
    SetReadyState = 93,
    Url = 94,
    BaseUrl = 95,
    ResolveUrl = 96,
    Cookie = 97,
    SetCookie = 98,
    ClearCookies = 99,
    // sync / lifecycle
    Drain = 100,
    JournalPending = 101,
    NeedsDrain = 102,
    Teardown = 103,
    ClearEventListeners = 104,
    // queries
    GetElementById = 110,
    QuerySelector = 111,
    QuerySelectorAll = 112,
    QuerySelectorIn = 113,
    QuerySelectorAllIn = 114,
    GetElementsByTagName = 115,
    GetElementsByClassName = 116,
    GetElementsByName = 117,
    GetElementsById = 118,
    GetElementsByTagNameIn = 119,
    GetElementsByClassNameIn = 120,
    GetElementsByNameIn = 121,
    GetElementsByIdIn = 122,
    DocumentElement = 123,
    Head = 124,
    Body = 125,
    Contains = 126,
    IsConnected = 127,
}

impl DomOp {
    pub fn code(self) -> u16 {
        self as u16
    }
    pub fn from_code(code: u16) -> Option<DomOp> {
        use DomOp::*;
        Some(match code {
            1 => Ensure, 2 => Resolve, 3 => Release, 4 => Prune, 5 => Live,
            6 => Version, 7 => NodeType, 8 => Tag, 9 => Attr, 10 => Attrs,
            11 => Text, 12 => Parent, 13 => FirstChild, 14 => LastChild,
            15 => NextSibling, 16 => PrevSibling, 17 => Children, 18 => Select,
            19 => Bulk, 20 => Root, 21 => WrapMetadata, 22 => Subtree,
            30 => SetAttr, 31 => RemoveAttr, 32 => SetTextContent,
            33 => SetInnerText, 34 => SetNodeValue, 35 => ClassListAdd,
            36 => ClassListRemove, 37 => ClassListToggle, 38 => ClassListReplace,
            39 => ClassListContains, 40 => ClassListValue, 41 => SetClassListValue,
            42 => ClassListLength, 43 => ClassListItem, 44 => StyleSetProperty,
            45 => StyleRemoveProperty, 46 => StyleGetProperty, 47 => StyleSetCssText,
            48 => StyleGetCssText, 49 => AppendChild, 50 => InsertBefore,
            51 => RemoveChild, 52 => ReplaceChild, 53 => Remove,
            54 => ClearChildren,
            60 => CreateElement, 61 => CreateElementNs, 62 => CreateTextNode,
            63 => CreateComment, 64 => CreateDocumentFragment, 65 => SetInnerHtml,
            66 => SetOuterHtml, 67 => SetUrl, 68 => SetAttrDirect,
            69 => RemoveAttrDirect, 70 => InnerHtml, 71 => OuterHtml,
            72 => InnerText, 73 => NodeName, 74 => NodeValue, 75 => LocalName,
            80 => AddEventListener, 81 => RemoveEventListener,
            82 => RemoveEventListenerByKey, 83 => RemoveAllEventListeners,
            84 => DispatchEvent, 85 => SetEventHandler, 86 => ListenerCount,
            87 => PruneStaleListeners, 90 => Title, 91 => SetTitle,
            92 => ReadyState, 93 => SetReadyState, 94 => Url, 95 => BaseUrl,
            96 => ResolveUrl, 97 => Cookie, 98 => SetCookie, 99 => ClearCookies,
            100 => Drain, 101 => JournalPending, 102 => NeedsDrain,
            103 => Teardown, 104 => ClearEventListeners, 110 => GetElementById,
            111 => QuerySelector, 112 => QuerySelectorAll, 113 => QuerySelectorIn,
            114 => QuerySelectorAllIn, 115 => GetElementsByTagName,
            116 => GetElementsByClassName, 117 => GetElementsByName,
            118 => GetElementsById, 119 => GetElementsByTagNameIn,
            120 => GetElementsByClassNameIn, 121 => GetElementsByNameIn,
            122 => GetElementsByIdIn, 123 => DocumentElement, 124 => Head,
            125 => Body, 126 => Contains, 127 => IsConnected,
            _ => return None,
        })
    }
}

/// Callback trait implemented by cdp to invoke a JS listener function.
/// `key` is the caller-provided listener identity (e.g. JS function id).
pub trait DomEventCallback: Send + Sync + 'static {
    fn invoke(&self, key: u64, event: &ScriptEvent);
}

impl<F> DomEventCallback for F
where
    F: Fn(u64, &ScriptEvent) + Send + Sync + 'static,
{
    fn invoke(&self, key: u64, event: &ScriptEvent) {
        self(key, event)
    }
}

// ---------------------------------------------------------------------------
// Compact request reader
// ---------------------------------------------------------------------------

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }
    fn u8(&mut self) -> Result<u8, DomStatus> {
        let b = *self.buf.get(self.pos).ok_or(DomStatus::InvalidPayload)?;
        self.pos += 1;
        Ok(b)
    }
    fn uvarint(&mut self) -> Result<u64, DomStatus> {
        let mut out = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.u8()?;
            out |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return Ok(out);
            }
            shift += 7;
            if shift >= 64 {
                return Err(DomStatus::InvalidPayload);
            }
        }
    }
    fn u32le(&mut self) -> Result<u32, DomStatus> {
        let b = self
            .buf
            .get(self.pos..self.pos + 4)
            .ok_or(DomStatus::InvalidPayload)?;
        self.pos += 4;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn str(&mut self) -> Result<&'a str, DomStatus> {
        let len = self.uvarint()? as usize;
        let bytes = self
            .buf
            .get(self.pos..self.pos + len)
            .ok_or(DomStatus::InvalidPayload)?;
        self.pos += len;
        std::str::from_utf8(bytes).map_err(|_| DomStatus::InvalidPayload)
    }
    fn opt_str(&mut self) -> Result<Option<&'a str>, DomStatus> {
        let present = self.u8()?;
        let s = self.str()?;
        Ok(if present != 0 { Some(s) } else { None })
    }
    fn opt_handle(&mut self) -> Result<Option<WrapperHandle>, DomStatus> {
        let slot1 = self.uvarint()?;
        if slot1 == 0 {
            return Ok(None);
        }
        let gen = self.uvarint()?;
        if slot1 > u32::MAX as u64 || gen > u32::MAX as u64 {
            return Err(DomStatus::InvalidPayload);
        }
        Ok(Some(WrapperHandle::new((slot1 - 1) as u32, gen as u32)))
    }
    fn handle(&mut self) -> Result<WrapperHandle, DomStatus> {
        self.opt_handle()?.ok_or(DomStatus::StaleHandle)
    }
    fn finish(&self) -> Result<(), DomStatus> {
        if self.remaining() == 0 {
            Ok(())
        } else {
            Err(DomStatus::InvalidPayload)
        }
    }
}

// ---------------------------------------------------------------------------
// Reply frame writers
// ---------------------------------------------------------------------------

fn write_bool(doc: &Document, out: &mut Vec<u8>, v: bool) {
    begin_frame(out, PayloadKind::Bool, doc.mutation_epoch());
    out.push(v as u8);
}

fn write_number(doc: &Document, out: &mut Vec<u8>, v: u64) {
    begin_frame(out, PayloadKind::Number, doc.mutation_epoch());
    put_uvarint(out, v);
}

fn write_string(doc: &Document, out: &mut Vec<u8>, v: Option<&str>) {
    begin_frame(out, PayloadKind::String, doc.mutation_epoch());
    match v {
        Some(s) => {
            out.push(1);
            put_str(out, s);
        }
        None => {
            out.push(0);
            put_str(out, "");
        }
    }
}

fn write_status(doc: &Document, out: &mut Vec<u8>, ok: bool, detail: u64) {
    begin_frame(out, PayloadKind::Status, doc.mutation_epoch());
    out.push(ok as u8);
    put_uvarint(out, detail);
}

fn write_node_id(doc: &Document, out: &mut Vec<u8>, node: Option<NodeId>) {
    begin_frame(out, PayloadKind::NodeId, doc.mutation_epoch());
    match node {
        Some(n) => {
            out.push(1);
            put_uvarint(out, n.0 as u64);
        }
        None => {
            out.push(0);
            put_uvarint(out, 0);
        }
    }
}

fn write_handle_list(doc: &Document, out: &mut Vec<u8>, handles: &[WrapperHandle]) {
    begin_frame(out, PayloadKind::HandleList, doc.mutation_epoch());
    out.extend_from_slice(&(handles.len() as u32).to_le_bytes());
    for &h in handles {
        put_handle(out, Some(h));
    }
}

fn write_drain_stats(doc: &Document, out: &mut Vec<u8>, st: &AppliedStats) {
    begin_frame(out, PayloadKind::Status, doc.mutation_epoch());
    out.push(st.is_clean() as u8);
    put_uvarint(out, st.ops as u64);
    put_uvarint(out, st.applied as u64);
    put_uvarint(out, st.dropped_stale as u64);
    put_uvarint(out, st.failed as u64);
    put_uvarint(out, st.noop as u64);
    put_uvarint(out, st.start_epoch as u64);
    put_uvarint(out, st.end_epoch as u64);
}

// ---------------------------------------------------------------------------
// Adapter
// ---------------------------------------------------------------------------

/// Engine-agnostic host-fn adapter over a [`ScriptDom`].
///
/// `dispatch` takes `&self` and locks the internal `Mutex<ScriptDom>`, so cdp
/// can store the adapter in an `Arc` and call it from any host fn. Exclusive
/// ops succeed only while the adapter holds the only `Arc<Document>` clone
/// (do not keep a separate long-lived `Arc<Document>` clone; use
/// [`DomHostAdapter::with_document`] for reads/extraction).
pub struct DomHostAdapter {
    sd: Mutex<ScriptDom>,
    callback: Option<Arc<dyn DomEventCallback>>,
}

impl DomHostAdapter {
    pub fn new(doc: Document) -> Self {
        Self {
            sd: Mutex::new(ScriptDom::new(doc)),
            callback: None,
        }
    }

    pub fn from_document(doc: Document) -> Self {
        Self::new(doc)
    }

    pub fn from_arc(doc: Arc<Document>) -> Self {
        Self {
            sd: Mutex::new(ScriptDom::from_arc(doc)),
            callback: None,
        }
    }

    pub fn from_script_dom(sd: ScriptDom) -> Self {
        Self {
            sd: Mutex::new(sd),
            callback: None,
        }
    }

    pub fn with_callback(mut self, cb: Arc<dyn DomEventCallback>) -> Self {
        self.callback = Some(cb);
        self
    }

    pub fn set_callback(&mut self, cb: Option<Arc<dyn DomEventCallback>>) {
        self.callback = cb;
    }

    pub fn callback(&self) -> Option<Arc<dyn DomEventCallback>> {
        self.callback.clone()
    }

    /// Run `f` with the underlying `ScriptDom` (locks the adapter).
    pub fn with_script_dom<R>(&self, f: impl FnOnce(&ScriptDom) -> R) -> R {
        let guard = self.sd.lock().unwrap_or_else(|e| e.into_inner());
        f(&guard)
    }

    /// Run `f` with the underlying `Document` (locks the adapter).
    pub fn with_document<R>(&self, f: impl FnOnce(&Document) -> R) -> R {
        let guard = self.sd.lock().unwrap_or_else(|e| e.into_inner());
        f(guard.document())
    }

    /// Run `f` with exclusive `&mut Document` (locks the adapter; fails with
    /// `SharedDocument` if another `Arc<Document>` clone is alive).
    pub fn with_document_mut<R>(
        &self,
        f: impl FnOnce(&mut Document) -> R,
    ) -> Result<R, ScriptDomError> {
        let mut guard = self.sd.lock().unwrap_or_else(|e| e.into_inner());
        let doc = guard.try_document_mut()?;
        Ok(f(doc))
    }

    pub fn into_script_dom(self) -> ScriptDom {
        self.sd.into_inner().unwrap_or_else(|e| e.into_inner())
    }

    /// Single entry point: dispatch `op` with compact request `payload`,
    /// writing the reply frame into `out` (cleared first). Returns `Ok` or an
    /// error code; on error `out` is cleared.
    pub fn dispatch(&self, op: DomOp, payload: &[u8], out: &mut Vec<u8>) -> DomStatus {
        let mut guard = self.sd.lock().unwrap_or_else(|e| e.into_inner());
        Self::dispatch_locked_with(&self.callback, &mut guard, op, payload, out)
    }

    /// Same as [`DomHostAdapter::dispatch`] but takes a raw op code; unknown
    /// codes return [`DomStatus::InvalidOp`].
    pub fn dispatch_code(&self, op: u16, payload: &[u8], out: &mut Vec<u8>) -> DomStatus {
        match DomOp::from_code(op) {
            Some(op) => self.dispatch(op, payload, out),
            None => {
                out.clear();
                DomStatus::InvalidOp
            }
        }
    }

    /// Lock-free variant for callers that already hold `&mut self`.
    pub fn dispatch_mut(&mut self, op: DomOp, payload: &[u8], out: &mut Vec<u8>) -> DomStatus {
        let cb = self.callback.clone();
        let sd = self.sd.get_mut().unwrap_or_else(|e| e.into_inner());
        Self::dispatch_locked_with(&cb, sd, op, payload, out)
    }

    /// Sync drain point (same as `dispatch(DomOp::Drain, ...)`).
    pub fn drain(&self) -> Result<AppliedStats, ScriptDomError> {
        let mut guard = self.sd.lock().unwrap_or_else(|e| e.into_inner());
        guard.drain()
    }

    /// Static drain for callers holding `&mut Document` (write-lock path).
    pub fn drain_document(doc: &mut Document) -> AppliedStats {
        ScriptDom::drain_document(doc)
    }

    fn make_listener(cb: &Option<Arc<dyn DomEventCallback>>, key: u64) -> ScriptListenerFn {
        let cb = cb.clone();
        Arc::new(move |ev: &ScriptEvent| {
            if let Some(cb) = &cb {
                cb.invoke(key, ev);
            }
        })
    }
}

impl DomHostAdapter {
    fn dispatch_locked_with(
        cb: &Option<Arc<dyn DomEventCallback>>,
        sd: &mut ScriptDom,
        op: DomOp,
        payload: &[u8],
        out: &mut Vec<u8>,
    ) -> DomStatus {
        out.clear();
        match Self::dispatch_inner(cb, sd, op, payload, out) {
            Ok(()) => DomStatus::Ok,
            Err(st) => {
                out.clear();
                st
            }
        }
    }

    fn dispatch_inner(
        cb: &Option<Arc<dyn DomEventCallback>>,
        sd: &mut ScriptDom,
        op: DomOp,
        payload: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), DomStatus> {
        use DomOp::*;
        let mut r = Reader::new(payload);
        match op {
            // ---------------- W424A bridge read ops ----------------
            Ensure => {
                let node = r.uvarint()?;
                r.finish()?;
                if node > u32::MAX as u64 {
                    return Err(DomStatus::InvalidPayload);
                }
                let doc = sd.document();
                doc.payload_ensure_handle(NodeId(node as u32), out);
            }
            Resolve => {
                let h = r.opt_handle()?;
                r.finish()?;
                let node = h.and_then(|h| sd.node_id(h));
                write_node_id(sd.document(), out, node);
            }
            Release => {
                let h = r.opt_handle()?;
                r.finish()?;
                let ok = h
                    .map(|h| sd.document().release_wrapper_handle(h))
                    .unwrap_or(false);
                write_bool(sd.document(), out, ok);
            }
            Prune => {
                r.finish()?;
                let n = sd.document().prune_wrapper_handles();
                write_number(sd.document(), out, n as u64);
            }
            Live => {
                r.finish()?;
                let n = sd.document().wrapper_live_count();
                write_number(sd.document(), out, n as u64);
            }
            Version => {
                let h = r.handle()?;
                r.finish()?;
                let node = sd.resolve(h)?;
                let v = sd.document().wrapper_version(node);
                write_number(sd.document(), out, v as u64);
            }
            NodeType => {
                let h = r.handle()?;
                r.finish()?;
                sd.resolve(h)?;
                let nt = sd.node_type(h).unwrap_or(0);
                write_number(sd.document(), out, nt as u64);
            }
            Tag => {
                let h = r.handle()?;
                r.finish()?;
                sd.resolve(h)?;
                let tag = sd.local_name(h);
                write_string(sd.document(), out, tag.as_deref());
            }
            Attr => {
                let h = r.handle()?;
                let name = r.str()?;
                r.finish()?;
                let node = sd.resolve(h)?;
                sd.document().payload_get_attr(node, name, out);
            }
            Attrs => {
                let h = r.handle()?;
                r.finish()?;
                let node = sd.resolve(h)?;
                if !sd.document().payload_node_record(node, RECORD_ATTRS, out) {
                    return Err(DomStatus::StaleHandle);
                }
            }
            Text => {
                let h = r.handle()?;
                let visible = r.u8()?;
                r.finish()?;
                let node = sd.resolve(h)?;
                if !sd
                    .document()
                    .payload_text_content(node, visible != 0, out)
                {
                    return Err(DomStatus::StaleHandle);
                }
            }
            Parent => {
                let h = r.handle()?;
                r.finish()?;
                let node = sd.resolve(h)?;
                sd.document().payload_parent(node, out);
            }
            FirstChild => {
                let h = r.handle()?;
                r.finish()?;
                let node = sd.resolve(h)?;
                sd.document().payload_first_child(node, out);
            }
            LastChild => {
                let h = r.handle()?;
                r.finish()?;
                let node = sd.resolve(h)?;
                sd.document().payload_last_child(node, out);
            }
            NextSibling => {
                let h = r.handle()?;
                r.finish()?;
                let node = sd.resolve(h)?;
                sd.document().payload_next_sibling(node, out);
            }
            PrevSibling => {
                let h = r.handle()?;
                r.finish()?;
                let node = sd.resolve(h)?;
                sd.document().payload_prev_sibling(node, out);
            }
            Children => {
                let h = r.handle()?;
                r.finish()?;
                let node = sd.resolve(h)?;
                sd.document().payload_children(node, out);
            }
            Select => {
                let h = r.handle()?;
                let selector = r.str()?;
                let exclude_root = r.u8()?;
                r.finish()?;
                let node = sd.resolve(h)?;
                sd.document()
                    .payload_query_selector_all(node, selector, exclude_root != 0, out)
                    .map_err(|_| DomStatus::SelectorError)?;
            }
            Bulk => {
                let h = r.handle()?;
                let flags = r.u32le()?;
                r.finish()?;
                let node = sd.resolve(h)?;
                let opts = ExtractionOptions {
                    include_text: flags & 1 != 0,
                    include_attrs: flags & 2 != 0,
                    include_links: flags & 4 != 0,
                    only_visible: flags & 8 != 0,
                };
                if !sd.document().payload_extraction(node, &opts, out) {
                    return Err(DomStatus::NotFound);
                }
            }
            Root => {
                r.finish()?;
                let doc = sd.document();
                match doc.document_element() {
                    Some(root) => {
                        doc.payload_ensure_handle(root, out);
                    }
                    None => doc.write_handle_frame(None, out),
                }
            }
            WrapMetadata => {
                let h = r.handle()?;
                r.finish()?;
                let node = sd.resolve(h)?;
                if !sd.document().payload_wrap_metadata(node, out) {
                    return Err(DomStatus::StaleHandle);
                }
            }
            Subtree => {
                let h = r.handle()?;
                let opts = r.u8()?;
                r.finish()?;
                let node = sd.resolve(h)?;
                sd.document().payload_subtree(node, opts, out);
            }
            _ => return Self::dispatch_inner_rest(cb, sd, op, &mut r, out),
        }
        Ok(())
    }
}

impl DomHostAdapter {
    fn dispatch_inner_rest(
        cb: &Option<Arc<dyn DomEventCallback>>,
        sd: &mut ScriptDom,
        op: DomOp,
        r: &mut Reader<'_>,
        out: &mut Vec<u8>,
    ) -> Result<(), DomStatus> {
        use DomOp::*;
        match op {
            // ---------------- journal mutations (&self) ----------------
            SetAttr => {
                let h = r.handle()?;
                let name = r.str()?;
                let value = r.str()?;
                r.finish()?;
                let seq = sd.set_attribute(h, name, value)?;
                write_number(sd.document(), out, seq);
            }
            RemoveAttr => {
                let h = r.handle()?;
                let name = r.str()?;
                r.finish()?;
                let seq = sd.remove_attribute(h, name)?;
                write_number(sd.document(), out, seq);
            }
            SetTextContent => {
                let h = r.handle()?;
                let text = r.str()?;
                r.finish()?;
                let seq = sd.set_text_content(h, text)?;
                write_number(sd.document(), out, seq);
            }
            SetInnerText => {
                let h = r.handle()?;
                let text = r.str()?;
                r.finish()?;
                let seq = sd.set_inner_text(h, text)?;
                write_number(sd.document(), out, seq);
            }
            SetNodeValue => {
                let h = r.handle()?;
                let value = r.str()?;
                r.finish()?;
                let seq = sd.set_node_value(h, value)?;
                write_number(sd.document(), out, seq);
            }
            ClassListAdd => {
                let h = r.handle()?;
                let token = r.str()?;
                r.finish()?;
                let seq = sd.class_list_add(h, token)?;
                write_number(sd.document(), out, seq);
            }
            ClassListRemove => {
                let h = r.handle()?;
                let token = r.str()?;
                r.finish()?;
                let seq = sd.class_list_remove(h, token)?;
                write_number(sd.document(), out, seq);
            }
            ClassListToggle => {
                let h = r.handle()?;
                let token = r.str()?;
                let force_present = r.u8()?;
                let force_value = r.u8()?;
                r.finish()?;
                let force = if force_present != 0 {
                    Some(force_value != 0)
                } else {
                    None
                };
                let seq = sd.class_list_toggle(h, token, force)?;
                write_number(sd.document(), out, seq);
            }
            ClassListReplace => {
                let h = r.handle()?;
                let old = r.str()?;
                let new = r.str()?;
                r.finish()?;
                let seq = sd.class_list_replace(h, old, new)?;
                write_number(sd.document(), out, seq);
            }
            ClassListContains => {
                let h = r.handle()?;
                let token = r.str()?;
                r.finish()?;
                sd.resolve(h)?;
                let v = sd.class_list_contains(h, token);
                write_bool(sd.document(), out, v);
            }
            ClassListValue => {
                let h = r.handle()?;
                r.finish()?;
                sd.resolve(h)?;
                let v = sd.class_list_value(h);
                write_string(sd.document(), out, Some(v.as_str()));
            }
            SetClassListValue => {
                let h = r.handle()?;
                let value = r.str()?;
                r.finish()?;
                let seq = sd.set_class_list_value(h, value)?;
                write_number(sd.document(), out, seq);
            }
            ClassListLength => {
                let h = r.handle()?;
                r.finish()?;
                sd.resolve(h)?;
                let n = sd.class_list_length(h);
                write_number(sd.document(), out, n as u64);
            }
            ClassListItem => {
                let h = r.handle()?;
                let index = r.uvarint()? as usize;
                r.finish()?;
                sd.resolve(h)?;
                let v = sd.class_list_item(h, index);
                write_string(sd.document(), out, v.as_deref());
            }
            StyleSetProperty => {
                let h = r.handle()?;
                let property = r.str()?;
                let value = r.str()?;
                let priority = r.opt_str()?;
                r.finish()?;
                let seq = sd.set_style_property(h, property, value, priority)?;
                write_number(sd.document(), out, seq);
            }
            StyleRemoveProperty => {
                let h = r.handle()?;
                let property = r.str()?;
                r.finish()?;
                let seq = sd.remove_style_property(h, property)?;
                write_number(sd.document(), out, seq);
            }
            StyleGetProperty => {
                let h = r.handle()?;
                let property = r.str()?;
                r.finish()?;
                sd.resolve(h)?;
                let v = sd.get_style_property(h, property);
                write_string(sd.document(), out, v.as_deref());
            }
            StyleSetCssText => {
                let h = r.handle()?;
                let css = r.str()?;
                r.finish()?;
                let seq = sd.set_style_css_text(h, css)?;
                write_number(sd.document(), out, seq);
            }
            StyleGetCssText => {
                let h = r.handle()?;
                r.finish()?;
                sd.resolve(h)?;
                let v = sd.get_style_css_text(h);
                write_string(sd.document(), out, Some(v.as_str()));
            }
            AppendChild => {
                let parent = r.handle()?;
                let child = r.handle()?;
                r.finish()?;
                let seq = sd.append_child(parent, child)?;
                write_number(sd.document(), out, seq);
            }
            InsertBefore => {
                let parent = r.handle()?;
                let child = r.handle()?;
                let reference = r.opt_handle()?;
                r.finish()?;
                let seq = sd.insert_before(parent, child, reference)?;
                write_number(sd.document(), out, seq);
            }
            RemoveChild => {
                let parent = r.handle()?;
                let child = r.handle()?;
                r.finish()?;
                let seq = sd.remove_child(parent, child)?;
                write_number(sd.document(), out, seq);
            }
            ReplaceChild => {
                let parent = r.handle()?;
                let new_child = r.handle()?;
                let old_child = r.handle()?;
                r.finish()?;
                let seq = sd.replace_child(parent, new_child, old_child)?;
                write_number(sd.document(), out, seq);
            }
            Remove => {
                let h = r.handle()?;
                r.finish()?;
                let seq = sd.remove(h)?.unwrap_or(0);
                write_number(sd.document(), out, seq);
            }
            ClearChildren => {
                let parent = r.handle()?;
                r.finish()?;
                let seq = sd.clear_children(parent)?;
                write_number(sd.document(), out, seq);
            }
            // ---------------- content reads ----------------
            InnerHtml => {
                let h = r.handle()?;
                r.finish()?;
                sd.resolve(h)?;
                let v = sd.inner_html(h);
                write_string(sd.document(), out, v.as_deref());
            }
            OuterHtml => {
                let h = r.handle()?;
                r.finish()?;
                sd.resolve(h)?;
                let v = sd.outer_html(h);
                write_string(sd.document(), out, v.as_deref());
            }
            InnerText => {
                let h = r.handle()?;
                r.finish()?;
                sd.resolve(h)?;
                let v = sd.inner_text(h);
                write_string(sd.document(), out, v.as_deref());
            }
            NodeName => {
                let h = r.handle()?;
                r.finish()?;
                sd.resolve(h)?;
                let v = sd.node_name(h);
                write_string(sd.document(), out, v.as_deref());
            }
            NodeValue => {
                let h = r.handle()?;
                r.finish()?;
                sd.resolve(h)?;
                let v = sd.node_value(h);
                write_string(sd.document(), out, v.as_deref());
            }
            LocalName => {
                let h = r.handle()?;
                r.finish()?;
                sd.resolve(h)?;
                let v = sd.local_name(h);
                write_string(sd.document(), out, v.as_deref());
            }
            // ---------------- exclusive ops (&mut Document) ----------------
            CreateElement => {
                let tag = r.str()?;
                r.finish()?;
                let h = sd.create_element(tag)?;
                sd.document().write_handle_frame(Some(h), out);
            }
            CreateElementNs => {
                let tag = r.str()?;
                let ns = r.opt_str()?;
                r.finish()?;
                let h = sd.create_element_ns(tag, ns)?;
                sd.document().write_handle_frame(Some(h), out);
            }
            CreateTextNode => {
                let data = r.str()?;
                r.finish()?;
                let h = sd.create_text_node(data)?;
                sd.document().write_handle_frame(Some(h), out);
            }
            CreateComment => {
                let data = r.str()?;
                r.finish()?;
                let h = sd.create_comment(data)?;
                sd.document().write_handle_frame(Some(h), out);
            }
            CreateDocumentFragment => {
                r.finish()?;
                let h = sd.create_document_fragment()?;
                sd.document().write_handle_frame(Some(h), out);
            }
            SetInnerHtml => {
                let h = r.handle()?;
                let html = r.str()?;
                r.finish()?;
                sd.set_inner_html(h, html)?;
                write_status(sd.document(), out, true, 0);
            }
            SetOuterHtml => {
                let h = r.handle()?;
                let html = r.str()?;
                r.finish()?;
                sd.set_outer_html(h, html)?;
                write_status(sd.document(), out, true, 0);
            }
            SetUrl => {
                let url = r.str()?;
                r.finish()?;
                sd.set_url(url)?;
                write_status(sd.document(), out, true, 0);
            }
            SetAttrDirect => {
                let h = r.handle()?;
                let name = r.str()?;
                let value = r.str()?;
                r.finish()?;
                let node = sd.resolve(h)?;
                let doc = sd.try_document_mut()?;
                if !doc.payload_set_attr(node, name, value, out) {
                    return Err(DomStatus::NotFound);
                }
            }
            RemoveAttrDirect => {
                let h = r.handle()?;
                let name = r.str()?;
                r.finish()?;
                let node = sd.resolve(h)?;
                let doc = sd.try_document_mut()?;
                if !doc.payload_remove_attr(node, name, out) {
                    return Err(DomStatus::NotFound);
                }
            }
            _ => return Self::dispatch_inner_tail(cb, sd, op, r, out),
        }
        Ok(())
    }
}

impl DomHostAdapter {
    fn dispatch_inner_tail(
        cb: &Option<Arc<dyn DomEventCallback>>,
        sd: &mut ScriptDom,
        op: DomOp,
        r: &mut Reader<'_>,
        out: &mut Vec<u8>,
    ) -> Result<(), DomStatus> {
        use DomOp::*;
        match op {
            // ---------------- events ----------------
            AddEventListener => {
                let target = r.handle()?;
                let event_type = r.str()?;
                let key = r.uvarint()?;
                let flags = r.u8()?;
                r.finish()?;
                let opts = AddEventListenerOptions {
                    capture: flags & 1 != 0,
                    once: flags & 2 != 0,
                    passive: flags & 4 != 0,
                };
                let listener = Self::make_listener(cb, key);
                let id = sd.add_event_listener_with_key(target, event_type, key, listener, opts)?;
                write_number(sd.document(), out, id.raw());
            }
            RemoveEventListener => {
                let target = r.handle()?;
                let event_type = r.str()?;
                let id = r.uvarint()?;
                r.finish()?;
                let ok = sd.remove_event_listener(target, event_type, ListenerId(id));
                write_bool(sd.document(), out, ok);
            }
            RemoveEventListenerByKey => {
                let target = r.handle()?;
                let event_type = r.str()?;
                let key = r.uvarint()?;
                let capture = r.u8()?;
                r.finish()?;
                let ok = sd.remove_event_listener_by_key(target, event_type, key, capture != 0);
                write_bool(sd.document(), out, ok);
            }
            RemoveAllEventListeners => {
                let target = r.handle()?;
                r.finish()?;
                let n = sd.remove_all_event_listeners(target);
                write_number(sd.document(), out, n as u64);
            }
            DispatchEvent => {
                let target = r.handle()?;
                let event_type = r.str()?;
                let flags = r.u8()?;
                r.finish()?;
                let ev = ScriptEvent::new(event_type, flags & 1 != 0, flags & 2 != 0)
                    .with_composed(flags & 4 != 0);
                let ret = sd.dispatch_event(target, ev)?;
                write_bool(sd.document(), out, ret);
            }
            SetEventHandler => {
                let target = r.handle()?;
                let property = r.str()?;
                let present = r.u8()?;
                let key = r.uvarint()?;
                r.finish()?;
                let handler = if present != 0 {
                    Some(Self::make_listener(cb, key))
                } else {
                    None
                };
                let id = sd.set_event_handler_property(target, property, handler)?;
                write_number(sd.document(), out, id.map(|i| i.raw()).unwrap_or(0));
            }
            ListenerCount => {
                r.finish()?;
                let n = sd.listener_count();
                write_number(sd.document(), out, n as u64);
            }
            PruneStaleListeners => {
                r.finish()?;
                let n = sd.prune_stale_listeners();
                write_number(sd.document(), out, n as u64);
            }
            // ---------------- document basics ----------------
            Title => {
                r.finish()?;
                let v = sd.title();
                write_string(sd.document(), out, Some(v.as_str()));
            }
            SetTitle => {
                let title = r.str()?;
                r.finish()?;
                sd.set_title(title)?;
                write_bool(sd.document(), out, true);
            }
            ReadyState => {
                r.finish()?;
                let v = sd.ready_state();
                write_string(sd.document(), out, Some(v));
            }
            SetReadyState => {
                let state = r.str()?;
                r.finish()?;
                let ok = sd.set_ready_state_str(state);
                write_bool(sd.document(), out, ok);
            }
            Url => {
                r.finish()?;
                let v = sd.url();
                write_string(sd.document(), out, Some(v.as_str()));
            }
            BaseUrl => {
                r.finish()?;
                let v = sd.base_url();
                write_string(sd.document(), out, v.as_deref());
            }
            ResolveUrl => {
                let href = r.str()?;
                r.finish()?;
                let v = sd.resolve_url(href);
                write_string(sd.document(), out, v.as_deref());
            }
            Cookie => {
                r.finish()?;
                let v = sd.cookie();
                write_string(sd.document(), out, Some(v.as_str()));
            }
            SetCookie => {
                let cookie = r.str()?;
                r.finish()?;
                sd.set_cookie(cookie)?;
                write_bool(sd.document(), out, true);
            }
            ClearCookies => {
                r.finish()?;
                sd.clear_cookies();
                write_status(sd.document(), out, true, 0);
            }
            // ---------------- sync / lifecycle ----------------
            Drain => {
                r.finish()?;
                let stats = sd.drain()?;
                write_drain_stats(sd.document(), out, &stats);
            }
            JournalPending => {
                r.finish()?;
                let n = sd.journal_pending_len();
                write_number(sd.document(), out, n as u64);
            }
            NeedsDrain => {
                r.finish()?;
                let v = sd.needs_drain();
                write_bool(sd.document(), out, v);
            }
            Teardown => {
                r.finish()?;
                sd.teardown();
                write_status(sd.document(), out, true, 0);
            }
            ClearEventListeners => {
                r.finish()?;
                sd.clear_event_listeners();
                write_status(sd.document(), out, true, 0);
            }
            // ---------------- queries ----------------
            GetElementById => {
                let id = r.str()?;
                r.finish()?;
                let h = sd.get_element_by_id(id);
                sd.document().write_handle_frame(h, out);
            }
            QuerySelector => {
                let selector = r.str()?;
                r.finish()?;
                let h = sd.query_selector(selector)?;
                sd.document().write_handle_frame(h, out);
            }
            QuerySelectorAll => {
                let selector = r.str()?;
                r.finish()?;
                let hs = sd.query_selector_all(selector)?;
                write_handle_list(sd.document(), out, &hs);
            }
            QuerySelectorIn => {
                let root = r.handle()?;
                let selector = r.str()?;
                r.finish()?;
                let h = sd.query_selector_in(root, selector)?;
                sd.document().write_handle_frame(h, out);
            }
            QuerySelectorAllIn => {
                let root = r.handle()?;
                let selector = r.str()?;
                r.finish()?;
                let hs = sd.query_selector_all_in(root, selector)?;
                write_handle_list(sd.document(), out, &hs);
            }
            GetElementsByTagName => {
                let tag = r.str()?;
                r.finish()?;
                let hs = sd.get_elements_by_tag_name(tag);
                write_handle_list(sd.document(), out, &hs);
            }
            GetElementsByClassName => {
                let class = r.str()?;
                r.finish()?;
                let hs = sd.get_elements_by_class_name(class);
                write_handle_list(sd.document(), out, &hs);
            }
            GetElementsByName => {
                let name = r.str()?;
                r.finish()?;
                let hs = sd.get_elements_by_name(name);
                write_handle_list(sd.document(), out, &hs);
            }
            GetElementsById => {
                let id = r.str()?;
                r.finish()?;
                let hs = sd.get_elements_by_id(id);
                write_handle_list(sd.document(), out, &hs);
            }
            GetElementsByTagNameIn => {
                let root = r.handle()?;
                let tag = r.str()?;
                r.finish()?;
                sd.resolve(root)?;
                let hs = sd.get_elements_by_tag_name_in(root, tag);
                write_handle_list(sd.document(), out, &hs);
            }
            GetElementsByClassNameIn => {
                let root = r.handle()?;
                let class = r.str()?;
                r.finish()?;
                sd.resolve(root)?;
                let hs = sd.get_elements_by_class_name_in(root, class);
                write_handle_list(sd.document(), out, &hs);
            }
            GetElementsByNameIn => {
                let root = r.handle()?;
                let name = r.str()?;
                r.finish()?;
                sd.resolve(root)?;
                let hs = sd.get_elements_by_name_in(root, name);
                write_handle_list(sd.document(), out, &hs);
            }
            GetElementsByIdIn => {
                let root = r.handle()?;
                let id = r.str()?;
                r.finish()?;
                sd.resolve(root)?;
                let hs = sd.get_elements_by_id_in(root, id);
                write_handle_list(sd.document(), out, &hs);
            }
            DocumentElement => {
                r.finish()?;
                let h = sd.document_element();
                sd.document().write_handle_frame(h, out);
            }
            Head => {
                r.finish()?;
                let h = sd.head();
                sd.document().write_handle_frame(h, out);
            }
            Body => {
                r.finish()?;
                let h = sd.body();
                sd.document().write_handle_frame(h, out);
            }
            Contains => {
                let ancestor = r.handle()?;
                let node = r.handle()?;
                r.finish()?;
                sd.resolve(ancestor)?;
                sd.resolve(node)?;
                let v = sd.contains(ancestor, node);
                write_bool(sd.document(), out, v);
            }
            IsConnected => {
                let h = r.handle()?;
                r.finish()?;
                sd.resolve(h)?;
                let v = sd.is_connected(h);
                write_bool(sd.document(), out, v);
            }
            _ => return Err(DomStatus::InvalidOp),
        }
        Ok(())
    }
}
