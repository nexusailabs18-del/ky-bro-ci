//! KYVELIX-W498A — lazy Rust DOM stack wired into cdp for script pages.
//!
//! The W485A `DomHostAdapter` (over the W466A `ScriptDom` / W445A journal /
//! W443A wrapper table) is owned per target by a [`DocHolder`]. Host fns
//! registered in `register_frame_host_fns` route JS DOM operations through
//! `DomHostAdapter::dispatch`; the prelude's `__kyvelix_load_document` /
//! `__kyvelix_dcl` are wrapped (from an injected JS runtime, so `prelude.js`
//! and its bytecode artifacts stay untouched) so a script page in extraction
//! mode runs against a native-backed document instead of the eager JS DOM
//! mirror (`class KEl` / `loadIntoDoc` / `parseFragment`).
//!
//! Fallback is fail-closed: any unsupported DOM API access throws
//! `__kyNativeUnsupported` inside the native loader, which returns the
//! `__KY_NATIVE_FALLBACK__` marker to cdp; cdp then re-runs the unchanged JS
//! shim load (native flag off) and replaces the adapter with a fresh parse of
//! the original HTML. No half-native state survives.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use dom::{DomHostAdapter, DomOp, DomStatus};
use serde_json::{json, Value};

/// Per-target document holder. The adapter owns the sole `Arc<Document>`
/// (exclusive ops — createElement/innerHTML/outerHTML/Drain — need it);
/// host fns capture the holder and always see the current adapter after a
/// navigation or a JS-shim mirror swap.
pub struct DocHolder {
    adapter: RwLock<Arc<DomHostAdapter>>,
    /// KYVELIX-W537A: bumped on every adapter swap (navigation / fallback /
    /// mirror rebuild) so caches keyed by (generation, mutation_epoch) can
    /// never collide across documents (parse_html starts at epoch 0).
    generation: Arc<AtomicU64>,
}

impl DocHolder {
    pub fn new(adapter: DomHostAdapter) -> Self {
        Self {
            adapter: RwLock::new(Arc::new(adapter)),
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn generation(&self) -> Arc<AtomicU64> {
        self.generation.clone()
    }

    pub fn from_document(doc: dom::Document) -> Self {
        Self::new(DomHostAdapter::new(doc))
    }

    pub fn adapter(&self) -> Arc<DomHostAdapter> {
        self.adapter
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// KYVELIX-W549A: borrow the current adapter under the read lock without
    /// cloning the Arc on every JS DOM op.
    pub fn with_adapter<R>(&self, f: impl FnOnce(&DomHostAdapter) -> R) -> R {
        let guard = self.adapter.read().unwrap_or_else(|e| e.into_inner());
        f(&guard)
    }

    pub fn replace_adapter(&self, adapter: DomHostAdapter) {
        *self.adapter.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(adapter);
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    pub fn with_document<R>(&self, f: impl FnOnce(&dom::Document) -> R) -> R {
        let guard = self.adapter.read().unwrap_or_else(|e| e.into_inner());
        guard.with_document(f)
    }

    /// KYVELIX-W563A/W567A: read-only fast host fn access that first drains
    /// any pending DOM journal so arena queries never observe stale state.
    pub fn with_drained_document<R>(&self, f: impl FnOnce(&dom::Document) -> R) -> R {
        let guard = self.adapter.read().unwrap_or_else(|e| e.into_inner());
        let need = guard.with_script_dom(|sd| sd.needs_drain());
        if need {
            let mut out = Vec::new();
            let _ = guard.dispatch(DomOp::Drain, &[], &mut out);
        }
        guard.with_document(f)
    }

    pub fn teardown(&self) {
        self.with_adapter(|a| {
            let mut out = Vec::new();
            let _ = a.dispatch(DomOp::Teardown, &[], &mut out);
        });
    }

    pub fn drain(&self) -> DomStatus {
        // KYVELIX-W537A: no persistent Arc<Document> clone exists any more
        // (StorState borrows per request), so Drain is a single dispatch.
        self.with_adapter(|a| {
            let mut out = Vec::new();
            a.dispatch(DomOp::Drain, &[], &mut out)
        })
    }
}

// ---------------------------------------------------------------------------
// Compact payload encode / reply decode (W430A frame format)
// ---------------------------------------------------------------------------

fn put_uvarint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    put_uvarint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

fn put_handle(out: &mut Vec<u8>, slot: u64, gen: u64) {
    if slot == 0 && gen == 0 {
        out.push(0);
    } else {
        put_uvarint(out, slot + 1);
        put_uvarint(out, gen);
    }
}

fn put_opt_str(out: &mut Vec<u8>, s: &str) {
    // KYVELIX-W537A: host_adapter's Reader::opt_str always consumes a string
    // length after the present byte (even when present == 0), so write it.
    out.push(if s.is_empty() { 0 } else { 1 });
    put_str(out, s);
}

struct R<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> R<'a> {
    fn new(b: &'a [u8]) -> Self {
        Self { b, p: 0 }
    }
    fn u8(&mut self) -> Option<u8> {
        let v = *self.b.get(self.p)?;
        self.p += 1;
        Some(v)
    }
    fn uvarint(&mut self) -> Option<u64> {
        let mut out = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.u8()?;
            out |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return Some(out);
            }
            shift += 7;
            if shift >= 64 {
                return None;
            }
        }
    }
    fn u32le(&mut self) -> Option<u32> {
        let s = self.b.get(self.p..self.p + 4)?;
        self.p += 4;
        Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn str(&mut self) -> Option<String> {
        let n = self.uvarint()? as usize;
        let s = self.b.get(self.p..self.p + n)?;
        self.p += n;
        Some(String::from_utf8_lossy(s).into_owned())
    }
    fn handle(&mut self) -> Option<(u64, u64)> {
        let v = self.uvarint()?;
        if v == 0 {
            return Some((0, 0));
        }
        let g = self.uvarint()?;
        Some((v - 1, g))
    }
}

fn decode_reply(op: DomOp, out: &[u8]) -> Value {
    let mut r = R::new(out);
    // frame header: magic "KP", version, kind, epoch
    if r.b.len() < 4 || r.b[0] != b'K' || r.b[1] != b'P' {
        return Value::Null;
    }
    r.p = 2;
    let _ver = r.u8();
    let kind = r.u8().unwrap_or(0);
    let _epoch = r.uvarint();
    match kind {
        5 => {
            // Handle
            let present = r.u8().unwrap_or(0);
            if present == 0 {
                return Value::Null;
            }
            match r.handle() {
                Some((s, g)) if !(s == 0 && g == 0) => json!([s, g]),
                _ => Value::Null,
            }
        }
        6 => {
            // HandleList -> flat [slot, gen, ...]
            let n = r.u32le().unwrap_or(0) as usize;
            let mut arr = Vec::with_capacity(n * 2);
            for _ in 0..n {
                match r.handle() {
                    Some((s, g)) => {
                        arr.push(json!(s));
                        arr.push(json!(g));
                    }
                    None => break,
                }
            }
            Value::Array(arr)
        }
        3 => {
            // Attr
            let present = r.u8().unwrap_or(0);
            if present == 0 {
                return Value::Null;
            }
            match r.str() {
                Some(s) => Value::String(s),
                None => Value::Null,
            }
        }
        7 => {
            // Text: u8 visible, u32le len, bytes
            let _vis = r.u8();
            let n = r.u32le().unwrap_or(0) as usize;
            let s = r.b.get(r.p..r.p + n).unwrap_or(&[]);
            Value::String(String::from_utf8_lossy(s).into_owned())
        }
        9 => Value::Bool(r.u8().unwrap_or(0) != 0),
        10 => json!(r.uvarint().unwrap_or(0)),
        11 => {
            // String: u8 present + str
            let present = r.u8().unwrap_or(0);
            if present == 0 {
                return Value::Null;
            }
            match r.str() {
                Some(s) => Value::String(s),
                None => Value::Null,
            }
        }
        12 => {
            // Status: u8 ok + uvarint detail (Drain carries 8 fields)
            let ok = r.u8().unwrap_or(0) != 0;
            let d1 = r.uvarint().unwrap_or(0);
            if op == DomOp::Drain {
                let applied = r.uvarint().unwrap_or(0);
                let dropped = r.uvarint().unwrap_or(0);
                let failed = r.uvarint().unwrap_or(0);
                let noop = r.uvarint().unwrap_or(0);
                let start = r.uvarint().unwrap_or(0);
                let end = r.uvarint().unwrap_or(0);
                json!([ok, d1, applied, dropped, failed, noop, start, end])
            } else {
                json!([ok, d1])
            }
        }
        13 => {
            // NodeId
            let present = r.u8().unwrap_or(0);
            if present == 0 {
                return Value::Null;
            }
            json!(r.uvarint().unwrap_or(0))
        }
        1 => decode_node_record(&mut r),
        2 => {
            // NodeBatch: u32le count + count node records
            let n = r.u32le().unwrap_or(0) as usize;
            let mut arr = Vec::with_capacity(n);
            for _ in 0..n {
                arr.push(decode_node_record(&mut r));
            }
            Value::Array(arr)
        }
        4 => {
            // MutationAck: u8 ok, uvarint version
            let ok = r.u8().unwrap_or(0) != 0;
            let v = r.uvarint().unwrap_or(0);
            if ok {
                json!(v)
            } else {
                json!(-1)
            }
        }
        _ => Value::Null,
    }
}

fn decode_node_record(r: &mut R) -> Value {
    let opts = r.u8().unwrap_or(0);
    let nt = r.u8().unwrap_or(0);
    let _flags = r.u8().unwrap_or(0);
    let _vis = r.u8().unwrap_or(0);
    let _ver = r.uvarint().unwrap_or(0);
    let self_h = r.handle().unwrap_or((0, 0));
    let mut obj = serde_json::Map::new();
    obj.insert("nt".to_string(), json!(nt));
    obj.insert("self".to_string(), json!([self_h.0, self_h.1]));
    if opts & 1 != 0 {
        obj.insert(
            "tag".to_string(),
            Value::String(r.str().unwrap_or_default()),
        );
    }
    if opts & 2 != 0 {
        obj.insert(
            "text".to_string(),
            Value::String(r.str().unwrap_or_default()),
        );
    }
    if opts & 4 != 0 {
        let n = r.uvarint().unwrap_or(0) as usize;
        let mut arr = Vec::with_capacity(n * 2);
        for _ in 0..n {
            arr.push(Value::String(r.str().unwrap_or_default()));
            arr.push(Value::String(r.str().unwrap_or_default()));
        }
        obj.insert("attrs".to_string(), Value::Array(arr));
    }
    if opts & 8 != 0 {
        let h = r.handle().unwrap_or((0, 0));
        obj.insert(
            "parent".to_string(),
            if h.0 == 0 && h.1 == 0 {
                Value::Null
            } else {
                json!([h.0, h.1])
            },
        );
    }
    if opts & 16 != 0 {
        let h = r.handle().unwrap_or((0, 0));
        obj.insert(
            "prev".to_string(),
            if h.0 == 0 && h.1 == 0 {
                Value::Null
            } else {
                json!([h.0, h.1])
            },
        );
    }
    if opts & 32 != 0 {
        let h = r.handle().unwrap_or((0, 0));
        obj.insert(
            "next".to_string(),
            if h.0 == 0 && h.1 == 0 {
                Value::Null
            } else {
                json!([h.0, h.1])
            },
        );
    }
    if opts & 64 != 0 {
        let n = r.uvarint().unwrap_or(0) as usize;
        let mut arr = Vec::with_capacity(n * 2);
        for _ in 0..n {
            let h = r.handle().unwrap_or((0, 0));
            arr.push(json!(h.0));
            arr.push(json!(h.1));
        }
        obj.insert("kids".to_string(), Value::Array(arr));
    }
    Value::Object(obj)
}

fn arg_u64(args: &[Box<dyn jsrt::engine::JsValueHandle>], i: usize) -> u64 {
    args.get(i)
        .and_then(|a| a.to_json().as_u64())
        .unwrap_or(0)
}

fn arg_str(args: &[Box<dyn jsrt::engine::JsValueHandle>], i: usize) -> String {
    args.get(i).map(|a| a.to_display_string()).unwrap_or_default()
}

/// Build the compact request payload for `op` directly from the generic
/// host-fn args `(op, n1..n6, s1..s3)`.
///
/// KYVELIX-W549A: only convert the arguments the op actually uses (the old
/// path ran `to_json` on all 6 numbers and `to_display_string` on all 3
/// strings for every op — 3 String allocations + 6 Values per DOM read).
fn build_payload_args(
    op: DomOp,
    args: &[Box<dyn jsrt::engine::JsValueHandle>],
    out: &mut Vec<u8>,
) {
    use DomOp::*;
    out.clear();
    let handle = |out: &mut Vec<u8>, a: usize, b: usize| {
        put_handle(out, arg_u64(args, a), arg_u64(args, b));
    };
    let string = |out: &mut Vec<u8>, i: usize| {
        put_str(out, &arg_str(args, i));
    };
    match op {
        NodeType | Tag | Attrs | Parent | FirstChild | LastChild | NextSibling
        | PrevSibling | Children | InnerHtml | OuterHtml | InnerText | NodeName
        | NodeValue | LocalName | ClassListValue | ClassListLength | StyleGetCssText
        | Remove | ClearChildren | RemoveAllEventListeners | IsConnected | WrapMetadata => {
            handle(out, 1, 2);
        }
        Attr | RemoveAttr | SetTextContent | SetInnerText | SetNodeValue
        | ClassListAdd | ClassListRemove | ClassListContains | SetClassListValue
        | StyleRemoveProperty | StyleGetProperty | StyleSetCssText => {
            handle(out, 1, 2);
            string(out, 7);
        }
        SetTitle | SetReadyState | ResolveUrl | SetCookie | GetElementById
        | QuerySelector | QuerySelectorAll | GetElementsByTagName
        | GetElementsByClassName | GetElementsByName | GetElementsById
        | CreateElement | CreateTextNode | CreateComment | SetUrl => {
            string(out, 7);
        }
        Text => {
            handle(out, 1, 2);
            out.push(if arg_u64(args, 3) != 0 { 1 } else { 0 });
        }
        Select => {
            handle(out, 1, 2);
            string(out, 7);
            out.push(if arg_u64(args, 3) != 0 { 1 } else { 0 });
        }
        SetAttr | SetAttrDirect => {
            handle(out, 1, 2);
            string(out, 7);
            string(out, 8);
        }
        ClassListToggle => {
            handle(out, 1, 2);
            string(out, 7);
            out.push(if arg_u64(args, 3) != 0 { 1 } else { 0 });
            out.push(if arg_u64(args, 4) != 0 { 1 } else { 0 });
        }
        ClassListReplace => {
            handle(out, 1, 2);
            string(out, 7);
            string(out, 8);
        }
        ClassListItem => {
            handle(out, 1, 2);
            put_uvarint(out, arg_u64(args, 3));
        }
        StyleSetProperty => {
            handle(out, 1, 2);
            string(out, 7);
            string(out, 8);
            let s2 = arg_str(args, 9);
            put_opt_str(out, &s2);
        }
        AppendChild | RemoveChild | Contains => {
            handle(out, 1, 2);
            handle(out, 3, 4);
        }
        InsertBefore | ReplaceChild => {
            handle(out, 1, 2);
            handle(out, 3, 4);
            handle(out, 5, 6);
        }
        CreateElementNs => {
            string(out, 7);
            let s1 = arg_str(args, 8);
            put_opt_str(out, &s1);
        }
        SetInnerHtml | SetOuterHtml => {
            handle(out, 1, 2);
            string(out, 7);
        }
        AddEventListener => {
            handle(out, 1, 2);
            string(out, 7);
            put_uvarint(out, arg_u64(args, 3));
            out.push((arg_u64(args, 4) & 0xff) as u8);
        }
        RemoveEventListener => {
            handle(out, 1, 2);
            string(out, 7);
            put_uvarint(out, arg_u64(args, 3));
        }
        RemoveEventListenerByKey => {
            handle(out, 1, 2);
            string(out, 7);
            put_uvarint(out, arg_u64(args, 3));
            out.push(if arg_u64(args, 4) != 0 { 1 } else { 0 });
        }
        DispatchEvent => {
            handle(out, 1, 2);
            string(out, 7);
            out.push((arg_u64(args, 3) & 0xff) as u8);
        }
        SetEventHandler => {
            handle(out, 1, 2);
            string(out, 7);
            out.push(if arg_u64(args, 3) != 0 { 1 } else { 0 });
            put_uvarint(out, arg_u64(args, 4));
        }
        QuerySelectorIn | QuerySelectorAllIn | GetElementsByTagNameIn
        | GetElementsByClassNameIn | GetElementsByNameIn | GetElementsByIdIn => {
            handle(out, 1, 2);
            string(out, 7);
        }
        // no-arg ops: Ensure/Resolve/Release/Prune/Live/Version/Bulk/Root/
        // Subtree/CreateDocumentFragment/Title/ReadyState/Url/BaseUrl/Cookie/
        // ClearCookies/Drain/JournalPending/NeedsDrain/Teardown/
        // ClearEventListeners/ListenerCount/PruneStaleListeners/
        // DocumentElement/Head/Body
        _ => {}
    }
}

struct DomScratch {
    payload: Vec<u8>,
    out: Vec<u8>,
    sel: Vec<(String, css::Selector)>,
    /// KYVELIX-W745A: the [`SCRATCH_EPOCH`] value this thread's buffers were
    /// last used under. A close of the last live target bumps the epoch, so
    /// every worker thread drops its retained reply buffers (and the parsed
    /// selector keys) the next time it touches the bridge — no cross-thread
    /// access needed.
    epoch: u64,
}

impl DomScratch {
    /// Drop the retained buffers. `out` grows to the largest reply this
    /// thread ever produced (`InnerHtml`/`OuterHtml`/`Bulk` on a big page =
    /// hundreds of KB), so it is shrunk, not just cleared.
    fn release(&mut self) {
        self.payload.clear();
        self.payload.shrink_to_fit();
        self.out.clear();
        if self.out.capacity() > 64 * 1024 {
            self.out.shrink_to_fit();
        }
        // Hash-sized keys: 128 parsed selectors is the cap, but a
        // pathological selector is long, so drop them wholesale.
        self.sel.clear();
        self.sel.shrink_to_fit();
    }
}

thread_local! {
    static DOM_SCRATCH: std::cell::RefCell<DomScratch> = std::cell::RefCell::new(DomScratch {
        payload: Vec::with_capacity(128),
        out: Vec::with_capacity(256),
        sel: Vec::new(),
        epoch: 0,
    });
}

/// KYVELIX-W745A: bumped when the **last** live target closes. Every
/// thread's [`DOM_SCRATCH`] compares against it on next use and releases its
/// retained buffers (W739A/W740A floor spec: the per-thread reply buffers and
/// the 128 parsed selector keys outlived every closed world).
static SCRATCH_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// KYVELIX-W745A: release this thread's retained DOM-bridge scratch.
fn release_thread_scratch() {
    DOM_SCRATCH.with(|cell| {
        let mut sc = cell.borrow_mut();
        sc.release();
        sc.epoch = SCRATCH_EPOCH.load(std::sync::atomic::Ordering::Acquire);
    });
}

/// KYVELIX-W745A: called by `Target.closeTarget` when it removed the last
/// live page target. Drops this thread's scratch immediately and invalidates
/// every other thread's on next use.
pub fn note_last_target_closed() {
    SCRATCH_EPOCH.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    release_thread_scratch();
    crate::vis_index::note_last_target_closed();
}

/// Release this thread's scratch if another thread saw the last target close.
#[inline]
fn refresh_scratch(sc: &mut DomScratch) {
    let e = SCRATCH_EPOCH.load(std::sync::atomic::Ordering::Acquire);
    if sc.epoch != e {
        sc.epoch = e;
        sc.release();
    }
}

fn parse_sel_cached(sel: &str) -> Option<css::Selector> {
    if sel.is_empty() {
        return None;
    }
    DOM_SCRATCH.with(|cell| {
        let mut sc = cell.borrow_mut();
        refresh_scratch(&mut sc);
        if let Some((_, p)) = sc.sel.iter().find(|(k, _)| k == sel) {
            return Some(p.clone());
        }
        let parsed = css::parse_selector(sel).ok()?;
        if sc.sel.len() >= 128 {
            sc.sel.clear();
        }
        sc.sel.push((sel.to_string(), parsed.clone()));
        Some(parsed)
    })
}

fn handle_json(h: dom::WrapperHandle) -> Value {
    json!([h.slot() as u64, h.generation() as u64])
}

/// Register the DOM host fns on `ctx`.
///
/// KYVELIX-W549A: the dead Rust-side event bridge (duplicate AddEventListener
/// + EVENT_QUEUE + __kyNativeDomFireEvent) was removed; JS event dispatch
/// uses the prelude EventTarget only (the sole path JS dispatchEvent/click
/// ever reached). Per-op scratch payload/out buffers are thread-local, the
/// adapter is borrowed without an Arc clone, and only the op's used args are
/// converted from JS values.
pub fn register_dom_host_fns(
    ctx: &mut dyn jsrt::engine::JsContextHandle,
    holder: Arc<DocHolder>,
) {
    let holder_call = holder.clone();
    let _ = ctx.register_fn(
        "__kyvelix_dom_call",
        10,
        Box::new(move |_ctx, args: &[Box<dyn jsrt::engine::JsValueHandle>]| {
            let op_code = arg_u64(args, 0) as u16;
            let Some(op) = DomOp::from_code(op_code) else {
                return Ok(json!({ "__kyErr": DomStatus::InvalidOp.code() }));
            };
            let (reply, err) = DOM_SCRATCH.with(|cell| {
                let mut sc = cell.borrow_mut();
                let sc = &mut *sc;
                // KYVELIX-W745A: release buffers retained across the last
                // target close before this op reuses them.
                refresh_scratch(sc);
                let payload = &mut sc.payload;
                let out = &mut sc.out;
                build_payload_args(op, args, payload);
                holder_call.with_adapter(|adapter| {
                    // Read-your-writes: drain pending journal mutations before
                    // any op that reads arena state or depends on prior ops.
                    if !matches!(
                        op,
                        DomOp::Drain
                            | DomOp::Teardown
                            | DomOp::ClearEventListeners
                            | DomOp::JournalPending
                            | DomOp::NeedsDrain
                    ) {
                        let need = adapter.with_script_dom(|sd| sd.needs_drain());
                        if need {
                            let _ = adapter.dispatch(DomOp::Drain, &[], out);
                        }
                    }
                    let st = adapter.dispatch(op, payload, out);
                    if !st.is_ok() {
                        return (Value::Null, Some(st.code()));
                    }
                    (decode_reply(op, out), None)
                })
            });
            Ok(match err {
                Some(code) => json!({ "__kyErr": code }),
                None => reply,
            })
        }),
    );
    // Dedicated 2-arg wrap-metadata host fn (hot path: one call per node
    // wrapped; avoids the generic 10-arg conversion).
    let holder_w = holder.clone();
    let _ = ctx.register_fn(
        "__kyvelix_dom_wrap",
        2,
        Box::new(move |_ctx, args: &[Box<dyn jsrt::engine::JsValueHandle>]| {
            let slot = arg_u64(args, 0);
            let gen = arg_u64(args, 1);
            let (reply, err) = DOM_SCRATCH.with(|cell| {
                let mut sc = cell.borrow_mut();
                let sc = &mut *sc;
                // KYVELIX-W745A: release buffers retained across the last
                // target close before this op reuses them.
                refresh_scratch(sc);
                let payload = &mut sc.payload;
                let out = &mut sc.out;
                payload.clear();
                put_handle(payload, slot, gen);
                holder_w.with_adapter(|adapter| {
                    let need = adapter.with_script_dom(|sd| sd.needs_drain());
                    if need {
                        let _ = adapter.dispatch(DomOp::Drain, &[], out);
                    }
                    let st = adapter.dispatch(DomOp::WrapMetadata, payload, out);
                    if !st.is_ok() {
                        return (Value::Null, Some(st.code()));
                    }
                    (decode_reply(DomOp::WrapMetadata, out), None)
                })
            });
            Ok(match err {
                Some(code) => json!({ "__kyErr": code }),
                None => reply,
            })
        }),
    );
    // KYVELIX-W549A: O(1) element matches/closest via the css selector matcher
    // (the old JS path ran a full-subtree Select per ancestor).
    let holder_m = holder.clone();
    let _ = ctx.register_fn(
        "__kyvelix_dom_matches",
        3,
        Box::new(move |_ctx, args: &[Box<dyn jsrt::engine::JsValueHandle>]| {
            let slot = arg_u64(args, 0) as u32;
            let gen = arg_u64(args, 1) as u32;
            let sel = arg_str(args, 2);
            let Some(selector) = parse_sel_cached(&sel) else {
                return Ok(json!(false));
            };
            let handle = dom::WrapperHandle::new(slot, gen);
            let ok = holder_m.with_drained_document(|doc| {
                let Some(node) = doc.resolve_wrapper_handle(handle) else {
                    return false;
                };
                if !doc.node(node).map(|n| n.is_element()).unwrap_or(false) {
                    return false;
                }
                selector.matches(doc, node)
            });
            Ok(json!(ok))
        }),
    );
    let holder_c = holder.clone();
    let _ = ctx.register_fn(
        "__kyvelix_dom_closest",
        3,
        Box::new(move |_ctx, args: &[Box<dyn jsrt::engine::JsValueHandle>]| {
            let slot = arg_u64(args, 0) as u32;
            let gen = arg_u64(args, 1) as u32;
            let sel = arg_str(args, 2);
            let Some(selector) = parse_sel_cached(&sel) else {
                return Ok(Value::Null);
            };
            let handle = dom::WrapperHandle::new(slot, gen);
            let reply = holder_c.with_drained_document(|doc| {
                let Some(node) = doc.resolve_wrapper_handle(handle) else {
                    return Value::Null;
                };
                let mut cur = Some(node);
                while let Some(n) = cur {
                    let is_el = doc.node(n).map(|x| x.is_element()).unwrap_or(false);
                    if is_el && selector.matches(doc, n) {
                        return doc
                            .ensure_wrapper_handle(n)
                            .map(handle_json)
                            .unwrap_or(Value::Null);
                    }
                    cur = doc.parent(n);
                }
                Value::Null
            });
            Ok(reply)
        }),
    );
    // KYVELIX-W549A: first/last element child + childElementCount without
    // wrapping every child (old firstElementChild/childElementCount wrapped
    // the entire child list through WrapMetadata host calls).
    let holder_e = holder.clone();
    let _ = ctx.register_fn(
        "__kyvelix_dom_elem_child",
        3,
        Box::new(move |_ctx, args: &[Box<dyn jsrt::engine::JsValueHandle>]| {
            let slot = arg_u64(args, 0) as u32;
            let gen = arg_u64(args, 1) as u32;
            let last = arg_u64(args, 2) != 0;
            let handle = dom::WrapperHandle::new(slot, gen);
            let reply = holder_e.with_drained_document(|doc| {
                let Some(node) = doc.resolve_wrapper_handle(handle) else {
                    return Value::Null;
                };
                let mut cur = if last {
                    doc.last_child(node)
                } else {
                    doc.first_child(node)
                };
                while let Some(c) = cur {
                    if doc.node(c).map(|n| n.is_element()).unwrap_or(false) {
                        return doc
                            .ensure_wrapper_handle(c)
                            .map(handle_json)
                            .unwrap_or(Value::Null);
                    }
                    cur = if last {
                        doc.prev_sibling(c)
                    } else {
                        doc.next_sibling(c)
                    };
                }
                Value::Null
            });
            Ok(reply)
        }),
    );
    let holder_n = holder.clone();
    let _ = ctx.register_fn(
        "__kyvelix_dom_elem_count",
        2,
        Box::new(move |_ctx, args: &[Box<dyn jsrt::engine::JsValueHandle>]| {
            let slot = arg_u64(args, 0) as u32;
            let gen = arg_u64(args, 1) as u32;
            let handle = dom::WrapperHandle::new(slot, gen);
            let n = holder_n.with_drained_document(|doc| {
                let Some(node) = doc.resolve_wrapper_handle(handle) else {
                    return 0u64;
                };
                let Some(kids) = doc.children(node) else {
                    return 0u64;
                };
                kids.iter()
                    .filter(|&&c| doc.node(c).map(|n| n.is_element()).unwrap_or(false))
                    .count() as u64
            });
            Ok(json!(n))
        }),
    );
}

/// Evaluate the native-DOM JS runtime in `ctx` (after the prelude and the
/// host fns are installed, before `KY_SWEEP_JS` moves `__kyvelix_dom_call`
/// into the symbol registry).
pub fn install_native_dom_js(ctx: &mut dyn jsrt::engine::JsContextHandle) {
    let _ = ctx.eval(NATIVE_DOM_JS, "kyvelix-native-dom.js");
}

/// KYVELIX-W512A: wrap the network host fns so they throw unsupported while a
/// native load attempt is in progress (fail-closed before external effects).
/// Must run AFTER all host fns are registered and BEFORE `KY_SWEEP_JS`.
pub fn install_native_dom_gate(ctx: &mut dyn jsrt::engine::JsContextHandle) {
    let _ = ctx.eval(NATIVE_DOM_GATE_JS, "kyvelix-native-dom-gate.js");
}

pub const NATIVE_DOM_GATE_JS: &str = r##"(function(){
  'use strict';
  var I = globalThis[Symbol.for('kyvelix.internal')] || (globalThis[Symbol.for('kyvelix.internal')] = Object.create(null));
  function unsupported(what) {
    try { I.__kyNativeDomUnsupported = String(what); } catch (_) {}
    var e = new Error('native-dom unsupported: ' + what);
    e.__kyNativeUnsupported = true;
    throw e;
  }
  // ---- KYVELIX-WKA4/WKA11: realm-object gaps that break hydration ----------
  // WKA11 proved causally (shim A/B, Chrome as control) that React-19/Next
  // hydration error-boundaries unless BOTH the ChildNode mixin (above) AND
  // `visualViewport.addEventListener` exist; `createEventObject`/`window.event`
  // are undefined in Chrome 131 too, so they are not the cause. The prelude
  // seeds `visualViewport` as a bare literal and only adopts its class on one
  // path, so on the native realm it had no EventTarget methods at all. Patch
  // the shared realm object here (cdp-owned, no prelude blob change) with a
  // minimal but real EventTarget surface and real metrics. `ResizeObserver`'s
  // observe/unobserve/disconnect are missing in BOTH models (WKA11 268-name
  // set) — a never-firing observer is still better than a TypeError inside a
  // framework commit.
  (function () {
    try {
      var vv = globalThis.visualViewport;
      if (vv && typeof vv.addEventListener !== 'function') {
        var evts = Object.create(null);
        var api = {
          addEventListener: function (t, f) {
            var k = String(t);
            (evts[k] || (evts[k] = [])).push(f);
          },
          removeEventListener: function (t, f) {
            var a = evts[String(t)];
            if (!a) return;
            var i = a.indexOf(f);
            if (i >= 0) a.splice(i, 1);
          },
          dispatchEvent: function (e) {
            var a = evts[String(e && e.type)];
            if (a) for (var i = 0; i < a.length; i++) { try { a[i].call(this, e); } catch (_) {} }
            return true;
          }
        };
        for (var k in api) {
          try {
            Object.defineProperty(vv, k, {
              value: api[k], writable: true, configurable: true, enumerable: false
            });
          } catch (_) { try { vv[k] = api[k]; } catch (_) {} }
        }
      }
      if (vv) {
        var w = globalThis.innerWidth, h = globalThis.innerHeight;
        try { if (typeof vv.width !== 'number' || !vv.width) vv.width = w || 1280; } catch (_) {}
        try { if (typeof vv.height !== 'number' || !vv.height) vv.height = h || 720; } catch (_) {}
        try { if (typeof vv.scale !== 'number') vv.scale = 1; } catch (_) {}
        try { if (typeof vv.offsetLeft !== 'number') vv.offsetLeft = 0; } catch (_) {}
        try { if (typeof vv.offsetTop !== 'number') vv.offsetTop = 0; } catch (_) {}
        try { if (typeof vv.pageLeft !== 'number') vv.pageLeft = 0; } catch (_) {}
        try { if (typeof vv.pageTop !== 'number') vv.pageTop = 0; } catch (_) {}
      }
    } catch (_) {}
    try {
      var RO = globalThis.ResizeObserver;
      if (RO && RO.prototype) {
        if (typeof RO.prototype.observe !== 'function') RO.prototype.observe = function () {};
        if (typeof RO.prototype.unobserve !== 'function') RO.prototype.unobserve = function () {};
        if (typeof RO.prototype.disconnect !== 'function') RO.prototype.disconnect = function () {};
      }
    } catch (_) {}
  })();
  var GATED = ['__kyvelix_fetch_start', '__kyvelix_fetch_full', '__kyvelix_fetch_resource_start',
    '__kyvelix_fetch_resource_blocking', '__kyvelix_fetch_sheet_meta', '__kyvelix_fetch_nav',
    '__kyvelix_fetch_nav_start', '__kyvelix_fetch_sync', '__kyvelix_fetch_sync_meta',
    '__kyvelix_fetch_typed', '__kyvelix_send_ping'];
  for (var gi = 0; gi < GATED.length; gi++) {
    (function (name) {
      var orig = globalThis[name];
      if (typeof orig !== 'function') return;
      globalThis[name] = function () {
        if (I.__kyNativeDomLoading) unsupported(name);
        return orig.apply(this, arguments);
      };
    })(GATED[gi]);
  }
})();"##;

/// Marker returned by the native loader when it hits an unsupported API.
pub const FALLBACK_MARKER: &str = "__KY_NATIVE_FALLBACK__";

/// Whether native DOM mode is enabled (extraction mode default; env
/// `KYVELIX_NATIVE_DOM=0/off` opts out, `=1` forces on).
pub fn native_dom_enabled(extract: bool) -> bool {
    match std::env::var("KYVELIX_NATIVE_DOM") {
        Ok(v) => {
            let s = v.trim().to_ascii_lowercase();
            if matches!(s.as_str(), "0" | "false" | "no" | "off") {
                false
            } else if matches!(s.as_str(), "1" | "true" | "yes" | "on") {
                true
            } else {
                extract
            }
        }
        Err(_) => extract,
    }
}

/// Native-DOM JS runtime (injected after the prelude + host fns; wraps
/// `__kyvelix_load_document` / `__kyvelix_dcl` when `__kyNativeDomActive`).
pub const NATIVE_DOM_JS: &str = r##"(function(){
  'use strict';
  var I = globalThis[Symbol.for('kyvelix.internal')] || (globalThis[Symbol.for('kyvelix.internal')] = Object.create(null));
  var call = globalThis.__kyvelix_dom_call;
  var wrapFn = globalThis.__kyvelix_dom_wrap;
  var matchesFn = globalThis.__kyvelix_dom_matches;
  var closestFn = globalThis.__kyvelix_dom_closest;
  var elemChildFn = globalThis.__kyvelix_dom_elem_child;
  var elemCountFn = globalThis.__kyvelix_dom_elem_count;
  if (typeof call !== 'function') return;
  var OP = {
    NodeType:7, Tag:8, Attr:9, Attrs:10, Text:11, Parent:12, FirstChild:13, LastChild:14,
    NextSibling:15, PrevSibling:16, Children:17, Select:18,
    SetAttr:30, RemoveAttr:31, SetTextContent:32, SetInnerText:33, SetNodeValue:34,
    ClassListAdd:35, ClassListRemove:36, ClassListToggle:37, ClassListReplace:38,
    ClassListContains:39, ClassListValue:40, SetClassListValue:41, ClassListLength:42,
    ClassListItem:43, StyleSetProperty:44, StyleRemoveProperty:45, StyleGetProperty:46,
    StyleSetCssText:47, StyleGetCssText:48, AppendChild:49, InsertBefore:50, RemoveChild:51,
    ReplaceChild:52, Remove:53, ClearChildren:54,
    CreateElement:60, CreateElementNs:61, CreateTextNode:62, CreateComment:63,
    CreateDocumentFragment:64, SetInnerHtml:65, SetOuterHtml:66, SetUrl:67,
    InnerHtml:70, OuterHtml:71, InnerText:72, NodeName:73, NodeValue:74, LocalName:75,
    AddEventListener:80, RemoveEventListener:81, RemoveEventListenerByKey:82,
    RemoveAllEventListeners:83, DispatchEvent:84, SetEventHandler:85, ListenerCount:86,
    PruneStaleListeners:87,
    Title:90, SetTitle:91, ReadyState:92, SetReadyState:93, Url:94, BaseUrl:95,
    ResolveUrl:96, Cookie:97, SetCookie:98, ClearCookies:99,
    Drain:100, JournalPending:101, NeedsDrain:102, Teardown:103, ClearEventListeners:104,
    GetElementById:110, QuerySelector:111, QuerySelectorAll:112, QuerySelectorIn:113,
    QuerySelectorAllIn:114, GetElementsByTagName:115, GetElementsByClassName:116,
    GetElementsByName:117, GetElementsById:118, GetElementsByTagNameIn:119,
    GetElementsByClassNameIn:120, GetElementsByNameIn:121, GetElementsByIdIn:122,
    DocumentElement:123, Head:124, Body:125, Contains:126, IsConnected:127
  };
  // KYVELIX-W537A: op codes that can change computed style (attrs/class/
  // style/text/children/HTML/URL/events/title/cookie). Any successful call
  // invalidates the JS computed-style cache.
  var MUTATING = Object.create(null);
  (function () {
    var m = [30,31,32,33,34,35,36,37,38,41,44,45,47,49,50,51,52,53,54,65,66,67,84,85,91,98];
    for (var i = 0; i < m.length; i++) MUTATING[m[i]] = 1;
  })();
  function op(code, n1, n2, n3, n4, n5, n6, s1, s2, s3) {
    var r = call(code, n1 || 0, n2 || 0, n3 || 0, n4 || 0, n5 || 0, n6 || 0,
      s1 === undefined ? '' : String(s1), s2 === undefined ? '' : String(s2), s3 === undefined ? '' : String(s3));
    if (r && typeof r === 'object' && !Array.isArray(r) && r.__kyErr !== undefined) {
      var e = new Error('ky_dom_err:' + r.__kyErr);
      e.__kyDomErr = r.__kyErr;
      throw e;
    }
    if (MUTATING[code] && csCache) csCache.clear();
    if (MUTATING[code]) reflEpoch++;
    return r;
  }
  function unsupported(what) {
    try { I.__kyNativeDomUnsupported = String(what); } catch (_) {}
    var e = new Error('native-dom unsupported: ' + what);
    e.__kyNativeUnsupported = true;
    throw e;
  }
  // KYVELIX-WKA14: re-apply the WKA4/WKA11 realm-surface patch at the last
  // moment before the page's own scripts run.
  //
  // WKA4 injected the `visualViewport` EventTarget + metrics and the
  // `ResizeObserver` methods once, in `NATIVE_DOM_GATE_JS`, at world setup.
  // Measured on the WKA4 pin that patch DOES land on the QuickJS/JSC worlds
  // (`visualViewport` owns add/remove/dispatchEvent, `ResizeObserver.prototype`
  // owns observe/unobserve/disconnect) — nextjs.org's residual 65-char shell is
  // a post-load content wipe, not this patch (WKA14, see dispatch.rs). It is
  // still fragile by construction: it no-ops when `globalThis.visualViewport`
  // is absent at world setup (the prelude seeds it at install, but a realm
  // whose dom prelude materialises later — a fresh fallback realm, a frame
  // realm, or a future prelude reordering — would never be patched). Chrome
  // 131 exposes `visualViewport` as a `VisualViewport` instance with
  // EventTarget methods and `ResizeObserver.prototype.{observe,unobserve,
  // disconnect}` in every realm, so re-applying it here (idempotent, no
  // prelude blob change) makes the surface order-independent: it is in place
  // before the first byte of page JS in the realm that actually runs it.
  function patchRealmSurfaces() {
    var G = globalThis;
    try {
      var vv = G.visualViewport;
      if (vv && typeof vv === 'object' && typeof vv.addEventListener !== 'function') {
        var evts = Object.create(null);
        var api = {
          addEventListener: function (t, f) {
            var k = String(t);
            (evts[k] || (evts[k] = [])).push(f);
          },
          removeEventListener: function (t, f) {
            var a = evts[String(t)];
            if (!a) return;
            var i = a.indexOf(f);
            if (i >= 0) a.splice(i, 1);
          },
          dispatchEvent: function (e) {
            var a = evts[String(e && e.type)];
            if (a) for (var i = 0; i < a.length; i++) { try { a[i].call(this, e); } catch (_) {} }
            return true;
          }
        };
        for (var k2 in api) {
          try {
            Object.defineProperty(vv, k2, {
              value: api[k2], writable: true, configurable: true, enumerable: false
            });
          } catch (_) { try { vv[k2] = api[k2]; } catch (_) {} }
        }
      }
      if (vv && typeof vv === 'object') {
        var w = G.innerWidth, h = G.innerHeight;
        try { if (typeof vv.width !== 'number' || !vv.width) vv.width = w || 1280; } catch (_) {}
        try { if (typeof vv.height !== 'number' || !vv.height) vv.height = h || 720; } catch (_) {}
        try { if (typeof vv.scale !== 'number') vv.scale = 1; } catch (_) {}
        try { if (typeof vv.offsetLeft !== 'number') vv.offsetLeft = 0; } catch (_) {}
        try { if (typeof vv.offsetTop !== 'number') vv.offsetTop = 0; } catch (_) {}
        try { if (typeof vv.pageLeft !== 'number') vv.pageLeft = 0; } catch (_) {}
        try { if (typeof vv.pageTop !== 'number') vv.pageTop = 0; } catch (_) {}
      }
    } catch (_) {}
    try {
      var RO = G.ResizeObserver;
      if (RO && RO.prototype) {
        if (typeof RO.prototype.observe !== 'function') RO.prototype.observe = function () {};
        if (typeof RO.prototype.unobserve !== 'function') RO.prototype.unobserve = function () {};
        if (typeof RO.prototype.disconnect !== 'function') RO.prototype.disconnect = function () {};
      }
    } catch (_) {}
  }
  // KYVELIX-W549A: weak wrapper identity map (WeakRef when available) +
  // bounded sweep, so unreferenced wrappers do not pin the whole document's
  // Proxy object graph for the life of the page. Listeners are rooted (the
  // prelude EventTarget stores listener records on the wrapper object).
  var wrappers = new Map();
  var useWeak = (typeof WeakRef === 'function');
  var nextWrapSweep = 2048;
  var rootedWrappers = new Map();
  var rootCounts = new Map();
  var lsym = Symbol.for('kyvelix.listeners');
  var STRONG_WRAPPER_CAP = 8192;
  var STRONG_WRAPPER_KEEP = 4096;
  var docRef = null;
  // KYVELIX-W758A: `true` while a parser-inserted classic `<script>` found in
  // `<head>` runs — Chrome has no `<body>` yet at that point (see runScript).
  var headPhase = false;
  var csCache = new Map();
  var csFn = null;
  // KYVELIX-W710A: native mutation epoch for reflected-attribute memos
  // (currently `translate`, whose value is derived by walking ancestors).
  // Bumped by every mutating op and by metadata refresh, so a memo can only be
  // stale inside a mutation-free window.
  var reflEpoch = 0;
  function getWrapped(k) {
    var e = wrappers.get(k);
    if (e === undefined) return null;
    if (useWeak && (e instanceof WeakRef)) {
      var o = e.deref();
      if (o === undefined) { wrappers.delete(k); return null; }
      return o;
    }
    return e;
  }
  function setWrapped(k, o) {
    wrappers.set(k, useWeak ? new WeakRef(o) : o);
    if ((useWeak && wrappers.size >= nextWrapSweep) ||
        (!useWeak && wrappers.size >= STRONG_WRAPPER_CAP)) {
      sweepWrappers();
    }
  }
  function sweepWrappers() {
    // KYVELIX-W563A/W567A: root counts mirror the actual prelude listener
    // records (the prelude stores them on the target under `lsym`). This
    // releases wrappers whose listeners were removed directly (signal abort,
    // duplicate/mismatched remove) and never double-roots.
    if (rootedWrappers.size) {
      var deadRoots = [];
      rootedWrappers.forEach(function (t, k) {
        if (!t) { deadRoots.push(k); return; }
        var list = t[lsym];
        var n = 0;
        if (list) {
          for (var ty in list) {
            var arr = list[ty];
            if (arr && arr.length) n += arr.length;
          }
        }
        if (n > 0) rootCounts.set(k, n);
        else { deadRoots.push(k); rootCounts.delete(k); rootedWrappers.delete(k); }
      });
      for (var di = 0; di < deadRoots.length; di++) rootedWrappers.delete(deadRoots[di]);
    }
    if (useWeak) {
      var dead = [];
      wrappers.forEach(function (v, k) {
        if ((v instanceof WeakRef) && v.deref() === undefined) dead.push(k);
      });
      for (var i = 0; i < dead.length; i++) { wrappers.delete(dead[i]); csCache.delete(dead[i]); }
    } else if (wrappers.size > STRONG_WRAPPER_CAP) {
      // WeakRef-less fallback is bounded: evict the oldest non-rooted
      // wrapper entries (Map insertion order) down to the keep watermark.
      var evicted = [];
      var needEvict = wrappers.size - STRONG_WRAPPER_KEEP;
      wrappers.forEach(function (_v, k) {
        if (evicted.length < needEvict && !rootedWrappers.has(k)) evicted.push(k);
      });
      for (var ei = 0; ei < evicted.length; ei++) {
        wrappers.delete(evicted[ei]);
        csCache.delete(evicted[ei]);
      }
    }
    nextWrapSweep = Math.max(2048, wrappers.size * 2);
    if (csCache.size > 1024) csCache.clear();
  }
  var SAFE = { then:1, toJSON:1, constructor:1, toString:1, valueOf:1, hasOwnProperty:1,
    isPrototypeOf:1, propertyIsEnumerable:1, toLocaleString:1, __proto__:1 };
  var ALLOWED = Object.create(null);
  function allow(names) { for (var i = 0; i < names.length; i++) ALLOWED[names[i]] = 1; }
  function hkey(h) { return h[0] + ':' + h[1]; }
  function metaOf(h) {
    if (typeof wrapFn === 'function') {
      var m = wrapFn(h[0], h[1]);
      if (m && typeof m === 'object' && m.__kyErr !== undefined) return null;
      return m;
    }
    return op(21, h[0], h[1]);
  }
  function attrsFromFlat(flat) {
    var o = {};
    if (flat) for (var i = 0; i + 1 < flat.length; i += 2) o[flat[i]] = flat[i + 1];
    return o;
  }
  function makeFromMeta(h, meta) {
    var k = hkey(h);
    var w = getWrapped(k);
    if (w) return w;
    var obj;
    if (meta.nt === 1) obj = makeElement(h, meta);
    else if (meta.nt === 3) obj = makeText(h, meta);
    else if (meta.nt === 8) obj = makeComment(h, meta);
    else if (meta.nt === 11) obj = makeFragment(h, meta);
    else obj = makeGeneric(h, meta);
    setWrapped(k, obj);
    return obj;
  }
  function wrap(h) {
    if (!h || (h[0] === 0 && h[1] === 0)) return null;
    var k = hkey(h);
    var w = getWrapped(k);
    if (w) return w;
    var meta = null;
    try { meta = metaOf(h); } catch (e) { return null; }
    if (!meta || !meta.nt) return null;
    return makeFromMeta(h, meta);
  }
  function wrapList(flat) {
    var out = [];
    if (!flat) return out;
    for (var i = 0; i + 1 < flat.length; i += 2) {
      var w = wrap([flat[i], flat[i + 1]]);
      if (w) out.push(w);
    }
    return out;
  }
  // ---- KYVELIX-WKA4: model-aware degradation ------------------------------
  // The fail-closed rule throws on ANY unserved DOM name and discards the
  // whole realm. Measured on the WKA1 phase table that is the single biggest
  // remaining cost in extraction mode, because the names that actually fire
  // are names the legacy JS shim does not implement either:
  //   react.dev   `document.createEventObject` (IE-only; absent in Chrome)
  //   usa.gov     `element.doScroll`          (IE-only; absent in Chrome)
  //   aliexpress  `document.prerendering`     (Chrome boolean, not modelled)
  // Falling back for those buys nothing — the shim answers `undefined` too —
  // yet it costs a retired realm (~350-400 ms prelude) plus a full JS
  // re-tokenisation of the document (vercel 622 KB -> 431 ms `starttok`;
  // aliexpress 5,787 ms). So during the load attempt an UNMODELLED name now
  // behaves like Chrome on a document without it (read -> undefined, write ->
  // ordinary expando) and the native attempt continues; a name the prelude's
  // own JS DOM DOES model but the native surface cannot serve still fails
  // closed, because there the shim has a real implementation to offer.
  var DEGRADE = Object.create(null);   // "kind.name" -> 1 (unmodelled) | 2 (modelled)
  var degradeKeys = 0;
  var degradedNames = [];
  var DEGRADE_CAP = 32;
  // Names Chrome 131 does not have at all (IE/legacy) or has as a plain
  // boolean. Serving them as absent is *Chrome's own answer*, so no fallback
  // can do better; this table is the only place a document-level name is
  // allowed to degrade (a document name we merely fail to model stays
  // fail-closed — the shim's document is a plain object literal, so it cannot
  // be probed the way the element class hierarchy can).
  var ABSENT_IN_CHROME = {
    createEventObject: 1, fireEvent: 1, attachEvent: 1, detachEvent: 1,
    doScroll: 1, doScrollLeft: 1, doScrollTop: 1, ue_backdetect: 1,
    prerendering: 1, wasDiscarded: 1
  };
  // Names Chrome answers with `false` that the prelude model does not carry.
  var MODEL_FALSE = { 'document.prerendering': 1, 'document.wasDiscarded': 1 };
  function modelProtos(kind, target) {
    var out = [];
    try { var p = Object.getPrototypeOf(target); if (p) out.push(p); } catch (_) {}
    try {
      if (kind === 'element') { if (globalThis.HTMLElement) out.push(globalThis.HTMLElement.prototype); }
      else if (kind === 'text' || kind === 'comment') { if (globalThis.CharacterData) out.push(globalThis.CharacterData.prototype); }
      else if (kind === 'fragment') { if (globalThis.DocumentFragment) out.push(globalThis.DocumentFragment.prototype); }
      else if (globalThis.Node) out.push(globalThis.Node.prototype);
    } catch (_) {}
    return out;
  }
  // `true` = the JS shim models the name (a fallback could serve it) or we
  // cannot tell (fail closed, i.e. exactly the pre-WKA4 behaviour).
  function modelled(kind, target, k) {
    if (ABSENT_IN_CHROME[k] === 1) return false;
    var key = kind + '.' + k;
    var c = DEGRADE[key];
    if (c !== undefined) return c === 2;
    var found = true;   // unknown => fail closed
    if (kind !== 'document') {
      found = false;
      var ps = modelProtos(kind, target);
      for (var i = 0; i < ps.length; i++) {
        try { if (k in ps[i]) { found = true; break; } } catch (_) { found = true; break; }
      }
    }
    // Bounded negative/positive cache (fingerprint scripts probe thousands of
    // names; the map must never grow with the page).
    if (degradeKeys < 4096) { DEGRADE[key] = found ? 2 : 1; degradeKeys++; }
    return found;
  }
  function noteDegraded(name) {
    try {
      if (degradedNames.length < DEGRADE_CAP && degradedNames.indexOf(name) < 0) {
        degradedNames.push(name);
      }
      I.__kyNativeDomDegraded = degradedNames;
    } catch (_) {}
  }
  function makeHandler(kind) {
    return {
      get: function(target, k, recv) {
        if (typeof k === 'symbol') return Reflect.get(target, k, target);
        if (k.charCodeAt(0) === 95) return target[k];
        if (Object.prototype.hasOwnProperty.call(target, k)) return target[k];
        if (ALLOWED[k]) return Reflect.get(target, k, target);
        if (SAFE[k]) return Reflect.get(target, k, target);
        // KYVELIX-W549A: after load has committed there is no fallback; behave
        // like an object without the property (feature detection reads get
        // undefined) while still recording the name for diagnostics.
        if (!I.__kyNativeDomLoading) {
          try { I.__kyNativeDomUnsupported = kind + '.' + k; } catch (_) {}
          return undefined;
        }
        // KYVELIX-WKA4: an unmodelled name is absent in the shim as well —
        // answer it like Chrome instead of discarding the realm.
        if (!modelled(kind, target, k)) {
          noteDegraded(kind + '.' + k);
          return MODEL_FALSE[kind + '.' + k] ? false : undefined;
        }
        unsupported(kind + '.' + k);
      },
      set: function(target, k, v) {
        if (typeof k === 'symbol') { target[k] = v; return true; }
        if (k.charCodeAt(0) === 95) { target[k] = v; return true; }
        var d = Object.getOwnPropertyDescriptor(target, k);
        if (d && d.set) { d.set.call(target, v); return true; }
        if (d && d.writable !== false) { target[k] = v; return true; }
        if (ALLOWED[k]) {
          // KYVELIX-W712A: walk the WHOLE prototype chain. Wrapper objects can
          // now sit one level deeper (per-tag interface prototype ->
          // ELEM_PROTO), and the old one-level lookup turned every
          // `el.type = …` / `el.onclick = …` write into a fail-closed
          // `unsupported` — the exact `element.type=` fallback measured on
          // bbc.com.
          var pr = Object.getPrototypeOf(target), pd = null;
          while (pr && !pd) {
            pd = Object.getOwnPropertyDescriptor(pr, k);
            pr = Object.getPrototypeOf(pr);
          }
          if (pd && pd.set) { pd.set.call(target, v); return true; }
          if (pd && pd.writable !== false) { target[k] = v; return true; }
        }
        if (!I.__kyNativeDomLoading) { target[k] = v; return true; }
        // KYVELIX-WKA4: Chrome allows arbitrary expandos on DOM objects; an
        // unmodelled name is one of those, not a reason to discard the realm.
        if (!modelled(kind, target, k)) {
          noteDegraded(kind + '.' + k + '=');
          target[k] = v;
          return true;
        }
        unsupported(kind + '.' + k + '=');
      },
      has: function(target, k) {
        if (typeof k === 'symbol') return k in target;
        return k.charCodeAt(0) === 95 || !!ALLOWED[k] ||
          Object.prototype.hasOwnProperty.call(target, k);
      }
    };
  }
  var ELEM_HANDLER = makeHandler('element');
  var TEXT_HANDLER = makeHandler('text');
  var COMMENT_HANDLER = makeHandler('comment');
  var FRAG_HANDLER = makeHandler('fragment');
  var DOC_HANDLER = makeHandler('document');
  var NODE_HANDLER = makeHandler('node');
  function def(t, name, get, set) {
    Object.defineProperty(t, name, { get: get, set: set, configurable: true, enumerable: true });
  }
  function defHandlerProps(proto) {
    var names = ['abort','animationend','animationiteration','animationstart','blur','cancel',
      'canplay','change','click','close','contextmenu','copy','cut','dblclick','drag',
      'dragend','dragenter','dragleave','dragover','dragstart','drop','durationchange',
      'emptied','ended','error','focus','focusin','focusout','input','invalid','keydown',
      'keypress','keyup','load','loadeddata','loadedmetadata','loadstart','mousedown',
      'mouseenter','mouseleave','mousemove','mouseout','mouseover','mouseup','mousewheel',
      'paste','pause','play','playing','pointercancel','pointerdown','pointerenter',
      'pointerleave','pointermove','pointerout','pointerover','pointerup','progress',
      'ratechange','reset','resize','scroll','scrollend','seeked','seeking','select',
      'selectionchange','selectstart','stalled','submit','suspend','timeupdate','toggle',
      'touchcancel','touchend','touchmove','touchstart','transitioncancel','transitionend',
      'transitionrun','transitionstart','volumechange','waiting','wheel','readystatechange',
      'domcontentloaded','visibilitychange','unload'];
    for (var i = 0; i < names.length; i++) {
      (function (type) {
        var prop = 'on' + type;
        def(proto, prop,
          function () { return (this._handlers && this._handlers[prop]) || null; },
          function (v) {
            if (!this._handlers) this._handlers = Object.create(null);
            var old = this._handlers[prop] || null;
            if (old && old !== v) {
              try { remEvOf(this, type, old, false); } catch (_) {}
            }
            if (typeof v === 'function' || (v && typeof v.handleEvent === 'function')) {
              this._handlers[prop] = v;
              try { addEvOf(this, type, v, false); } catch (_) {}
            } else {
              delete this._handlers[prop];
            }
          });
        ALLOWED[prop] = 1;
      })(names[i]);
    }
  }
  function protoFor(nt) {
    try {
      if (nt === 1) return globalThis.HTMLElement ? globalThis.HTMLElement.prototype : Object.prototype;
      if (nt === 3) return globalThis.Text ? globalThis.Text.prototype : Object.prototype;
      if (nt === 8) return globalThis.Comment ? globalThis.Comment.prototype : Object.prototype;
      if (nt === 11) return globalThis.DocumentFragment ? globalThis.DocumentFragment.prototype : Object.prototype;
    } catch (_) {}
    return Object.prototype;
  }
  // KYVELIX-W611A: per-wrapper kid cache keyed by a mutation counter. Every
  // `children`/`childNodes` access used to re-wrap each kid (one host-fn call
  // per node), so `for (i < el.children.length)` was O(N^2).
  // KYVELIX-W615A: the cached arrays are now returned through a live
  // HTMLCollection-like view (cached per version) so `.length` is O(1) with NO
  // slice/allocation per access — W611A still copied the array on every read,
  // which kept the loop O(N^2) in allocations (W614A #6). Internal helpers use
  // the raw cached arrays directly (no copy).
  function kidsVer(t) { return t._kv | 0; }
  function bumpKids(t) { t._kv = (kidsVer(t) + 1) | 0; t._kc = null; t._ccA = null; t._ccE = null; }
  function ensureKids(t) {
    var c = t._kc;
    if (c && c.v === kidsVer(t)) return c;
    var kids = t._kids, out = [];
    for (var i = 0; i + 1 < kids.length; i += 2) {
      var w = wrap([kids[i], kids[i + 1]]);
      if (w) out.push(w);
    }
    var elems = [];
    for (var j = 0; j < out.length; j++) if (out[j].nodeType === 1) elems.push(out[j]);
    t._kc = { v: kidsVer(t), all: out, elems: elems };
    return t._kc;
  }
  // Internal: the cached arrays themselves (callers must not mutate).
  function kidsWrappedOf(t) { return ensureKids(t).all; }
  function elemKidsOf(t) { return ensureKids(t).elems; }
  // Public: a live HTMLCollection-like view over the cached array. Cached per
  // wrapper version so a `for (i<el.children.length)` loop allocates nothing
  // after the first access and `.length` reads the array length in O(1).
  var KID_COLL_HANDLER = {
    get: function (target, k) {
      if (typeof k === 'symbol') return Reflect.get(target, k, target);
      if (k === 'length') return target.length;
      if (k === 'item') return function (i) { var n = i | 0; return (n >= 0 && n < target.length) ? target[n] : null; };
      if (k === 'namedItem') return function (nm) { nm = String(nm); for (var i = 0; i < target.length; i++) { var e = target[i]; if (e && (e.id === nm || (e.getAttribute && e.getAttribute('name') === nm))) return e; } return null; };
      var idx = +k;
      if (idx === idx && (idx | 0) === idx && idx >= 0) return target[idx];
      return Reflect.get(target, k, target);
    },
    has: function (target, k) { return k in target; },
    ownKeys: function (target) { return Reflect.ownKeys(target); },
    getOwnPropertyDescriptor: function (target, k) { return Object.getOwnPropertyDescriptor(target, k); }
  };
  function makeKidColl(t, elemsOnly) {
    var c = ensureKids(t);
    var field = elemsOnly ? '_ccE' : '_ccA';
    var cc = t[field];
    if (cc && cc.v === c.v) return cc.coll;
    // One copy per version (not per access): a page that mutates the returned
    // collection corrupts only this copy, never the canonical cache.
    var arr = (elemsOnly ? c.elems : c.all).slice();
    var coll = new Proxy(arr, KID_COLL_HANDLER);
    t[field] = { v: c.v, coll: coll };
    return coll;
  }
  function elemChildOf(t, last) {
    var a = elemKidsOf(t);
    if (!a.length) return null;
    return last ? a[a.length - 1] : a[0];
  }
  function firstElemChildFast(t, last) {
    var h = t._h;
    if (typeof elemChildFn === 'function') {
      try {
        var r = elemChildFn(h[0], h[1], last ? 1 : 0);
        if (r) return wrap(r);
        return null;
      } catch (_) {}
    }
    return elemChildOf(t, last);
  }
  function elemCountFast(t) {
    var h = t._h;
    if (typeof elemCountFn === 'function') {
      try { return elemCountFn(h[0], h[1]) | 0; } catch (_) {}
    }
    return elemKidsOf(t).length;
  }
  function removeKidOf(t, hh) {
    var kids = t._kids;
    for (var i = 0; i + 1 < kids.length; i += 2) {
      if (kids[i] === hh[0] && kids[i + 1] === hh[1]) { kids.splice(i, 2); bumpKids(t); return; }
    }
  }
  function insertKidAtOf(t, hh, refH) {
    var kids = t._kids;
    if (!refH) { kids.push(hh[0], hh[1]); bumpKids(t); return; }
    for (var i = 0; i + 1 < kids.length; i += 2) {
      if (kids[i] === refH[0] && kids[i + 1] === refH[1]) { kids.splice(i, 0, hh[0], hh[1]); bumpKids(t); return; }
    }
    kids.push(hh[0], hh[1]);
    bumpKids(t);
  }
  function refreshOf(t) {
    var h = t._h;
    var m = null;
    try { m = metaOf(h); } catch (_) { m = null; }
    if (!m || !m.nt) return;
    t._tag = m.tag || '';
    t._attrs = attrsFromFlat(m.attrs);
    t._kids = m.kids ? m.kids.slice() : [];
    t._parentH = m.parent || null;
    t._prevH = m.prev || null;
    t._nextH = m.next || null;
    if (m.text !== undefined) t._text = m.text;
    bumpKids(t);
    reflEpoch++;
  }
  function detachCacheOf(c) {
    if (c && c._parentH) {
      var pw = getWrapped(hkey(c._parentH));
      if (pw && pw._removeKid) pw._removeKid(c._h);
    }
  }
  function attrOf(t, name) {
    var v = t._attrs[String(name)];
    return v === undefined ? null : v;
  }
  function attrNodeOf(t, name) {
    var v = attrOf(t, String(name));
    if (v === null) return null;
    var nm = String(name);
    return { name: nm, nodeName: nm.toUpperCase(), value: v, nodeValue: v, ownerElement: t };
  }
  // KYVELIX-W549A: live NamedNodeMap-like attributes object. React DOM does
  // `for (var e = el.attributes; e.length;) el.removeAttributeNode(e[0])`,
  // which requires length/indexed access to track removals live.
  function attributesOf(t) {
    if (t._attrsObj) return t._attrsObj;
    var base = {
      get length() { var n = 0; for (var k in t._attrs) n++; return n; },
      item: function (i) {
        var j = 0;
        for (var k in t._attrs) { if (j === (i | 0)) return attrNodeOf(t, k); j++; }
        return null;
      },
      getNamedItem: function (n) { return attrNodeOf(t, String(n)); },
      removeNamedItem: function (n) {
        var a = attrNodeOf(t, String(n));
        if (a) removeAttrOf(t, String(n));
        return a;
      },
      setNamedItem: function (a) {
        if (a && a.name !== undefined) setAttrOf(t, a.name, a.value === undefined ? '' : a.value);
        return a;
      }
    };
    var p = new Proxy(base, {
      get: function (target, k) {
        if (typeof k === 'string' && /^[0-9]+$/.test(k)) {
          var want = parseInt(k, 10), j = 0;
          for (var name in t._attrs) {
            if (j === want) return attrNodeOf(t, name);
            j++;
          }
          return undefined;
        }
        if (typeof k === 'symbol') return Reflect.get(target, k, target);
        return target[k];
      },
      has: function (target, k) {
        if (typeof k === 'string' && /^[0-9]+$/.test(k)) {
          var want = parseInt(k, 10), j = 0;
          for (var name in t._attrs) { if (j === want) return true; j++; }
          return false;
        }
        return k in target;
      },
      ownKeys: function () {
        var out = [], j = 0;
        for (var name in t._attrs) out.push(String(j++));
        return out;
      },
      getOwnPropertyDescriptor: function (target, k) {
        if (typeof k === 'string' && /^[0-9]+$/.test(k)) {
          var want = parseInt(k, 10), j = 0;
          for (var name in t._attrs) {
            if (j === want) return { value: attrNodeOf(t, name), writable: false, enumerable: true, configurable: true };
            j++;
          }
        }
        return undefined;
      }
    });
    t._attrsObj = p;
    return p;
  }
  function setAttrOf(t, name, val) {
    var h = t._h;
    op(OP.SetAttr, h[0], h[1], 0, 0, 0, 0, String(name), String(val));
    t._attrs[String(name)] = String(val);
    // KYVELIX-W758A: `s = createElement('script'); parent.appendChild(s);
    // s.src = …` / `s.setAttribute('src', …)` on an already-connected element
    // starts the script (html spec "prepare the script element"; W748A a5/b6).
    if (t && t._tag === 'script' && String(name) === 'src') {
      try { prepareInsertedScript(t); } catch (_) {}
    }
  }
  function removeAttrOf(t, name) {
    var h = t._h;
    op(OP.RemoveAttr, h[0], h[1], 0, 0, 0, 0, String(name));
    delete t._attrs[String(name)];
  }
  function syncRootForEvent(t) {
    if (!t || !t._h) return;
    var k = hkey(t._h);
    var list = t[lsym];
    var n = 0;
    if (list) {
      for (var ty in list) {
        var arr = list[ty];
        if (arr && arr.length) n += arr.length;
      }
    }
    if (n > 0) { rootCounts.set(k, n); rootedWrappers.set(k, t); }
    else { rootCounts.delete(k); rootedWrappers.delete(k); }
  }
  // KYVELIX-W549A: single event path — the prelude EventTarget (JS
  // dispatchEvent/click always used it; the duplicate Rust listener bridge
  // was never invoked from JS and is dropped).
  // KYVELIX-W563A/W567A: root the wrapper from the real listener records
  // AFTER add/remove, so duplicate adds, absent/wrong-capture removes and
  // throwing calls never over/under-count.
  function addEvOf(t, type, cb, opts) {
    if (typeof cb !== 'function' && !(cb && typeof cb.handleEvent === 'function')) return;
    try { globalThis.EventTarget.prototype.addEventListener.call(t, String(type), cb, opts); } catch (_) {}
    syncRootForEvent(t);
  }
  function remEvOf(t, type, cb, opts) {
    try { globalThis.EventTarget.prototype.removeEventListener.call(t, String(type), cb, opts); } catch (_) {}
    syncRootForEvent(t);
  }
  function dispatchEvOf(t, ev) {
    if (!ev || typeof ev !== 'object') throw new TypeError('dispatchEvent requires an Event');
    return globalThis.EventTarget.prototype.dispatchEvent.call(t, ev);
  }
  function classListOf(t) {
    if (t._classListObj) return t._classListObj;
    var h = t._h;
    var obj = {
      add: function() { for (var i = 0; i < arguments.length; i++) op(OP.ClassListAdd, h[0], h[1], 0, 0, 0, 0, String(arguments[i])); t._attrs['class'] = op(OP.Attr, h[0], h[1], 0, 0, 0, 0, 'class') || ''; },
      remove: function() { for (var i = 0; i < arguments.length; i++) op(OP.ClassListRemove, h[0], h[1], 0, 0, 0, 0, String(arguments[i])); var v = op(OP.Attr, h[0], h[1], 0, 0, 0, 0, 'class'); if (v === null) delete t._attrs['class']; else t._attrs['class'] = v; },
      toggle: function(tok, force) {
        var has = force === undefined ? 0 : 1;
        var fv = force ? 1 : 0;
        op(OP.ClassListToggle, h[0], h[1], has, fv, 0, 0, String(tok));
        var v = op(OP.Attr, h[0], h[1], 0, 0, 0, 0, 'class'); if (v === null) delete t._attrs['class']; else t._attrs['class'] = v;
        return force === undefined ? !op(OP.ClassListContains, h[0], h[1], 0, 0, 0, 0, String(tok)) : !!force;
      },
      replace: function(a, b) { op(OP.ClassListReplace, h[0], h[1], 0, 0, 0, 0, String(a), String(b)); var v = op(OP.Attr, h[0], h[1], 0, 0, 0, 0, 'class'); if (v === null) delete t._attrs['class']; else t._attrs['class'] = v; return true; },
      contains: function(tok) { return !!op(OP.ClassListContains, h[0], h[1], 0, 0, 0, 0, String(tok)); },
      item: function(i) { return op(OP.ClassListItem, h[0], h[1], i | 0); },
      get length() { return op(OP.ClassListLength, h[0], h[1]) | 0; },
      get value() { return op(OP.ClassListValue, h[0], h[1]) || ''; },
      set value(v) { op(OP.SetClassListValue, h[0], h[1], 0, 0, 0, 0, String(v)); t._attrs['class'] = op(OP.Attr, h[0], h[1], 0, 0, 0, 0, 'class') || ''; },
      toString: function() { return op(OP.ClassListValue, h[0], h[1]) || ''; }
    };
    t._classListObj = obj;
    return obj;
  }
  function cssPropName(k) {
    if (k === 'cssFloat') return 'float';
    return String(k).replace(/[A-Z]/g, function (m) { return '-' + m.toLowerCase(); });
  }
  function styleOf(t) {
    if (t._styleObj) return t._styleObj;
    var h = t._h;
    var base = {
      setProperty: function(p, v, prio) { op(OP.StyleSetProperty, h[0], h[1], 0, 0, 0, 0, String(p), String(v), prio ? String(prio) : ''); t._attrs['style'] = op(OP.Attr, h[0], h[1], 0, 0, 0, 0, 'style') || ''; },
      removeProperty: function(p) { op(OP.StyleRemoveProperty, h[0], h[1], 0, 0, 0, 0, String(p)); var v = op(OP.Attr, h[0], h[1], 0, 0, 0, 0, 'style'); if (v === null) delete t._attrs['style']; else t._attrs['style'] = v; },
      getPropertyValue: function(p) { return op(OP.StyleGetProperty, h[0], h[1], 0, 0, 0, 0, String(p)) || ''; },
      getPropertyPriority: function(p) {
        var name = String(p).trim().toLowerCase();
        if (!name) return '';
        var txt = t._attrs && t._attrs['style'];
        if (!txt) return '';
        txt = String(txt);
        var depth = 0, quote = 0, start = 0, found = '';
        for (var i = 0; i <= txt.length; i++) {
          var c = i < txt.length ? txt[i] : ';';
          if (quote) {
            if (c === '\\') { i++; continue; }
            if (c === quote) quote = 0;
            continue;
          }
          if (c === '"' || c === "'") { quote = c; continue; }
          if (c === '(' || c === '[') { depth++; continue; }
          if ((c === ')' || c === ']') && depth > 0) { depth--; continue; }
          if (c === ';' && depth === 0) {
            var decl = txt.slice(start, i);
            start = i + 1;
            var colon = -1;
            for (var j = 0; j < decl.length; j++) {
              var d = decl[j];
              if (d === ':' && colon < 0) { colon = j; break; }
            }
            if (colon > 0) {
              var prop = decl.slice(0, colon).trim().toLowerCase();
              if (prop === name) {
                var val = decl.slice(colon + 1).trim();
                if (/!\s*important\s*$/i.test(val)) found = 'important';
              }
            }
          }
        }
        return found;
      },
      get cssText() { return op(OP.StyleGetCssText, h[0], h[1]) || ''; },
      set cssText(v) { op(OP.StyleSetCssText, h[0], h[1], 0, 0, 0, 0, String(v)); t._attrs['style'] = op(OP.Attr, h[0], h[1], 0, 0, 0, 0, 'style') || ''; }
    };
    var p = new Proxy(base, {
      get: function (target, k) {
        if (typeof k === 'symbol') return Reflect.get(target, k, target);
        if (k in target) return Reflect.get(target, k, target);
        if (k === 'length') return 0;
        return op(OP.StyleGetProperty, h[0], h[1], 0, 0, 0, 0, cssPropName(k)) || '';
      },
      set: function (target, k, v) {
        if (typeof k === 'symbol') { target[k] = v; return true; }
        if (k === 'cssText') { target.cssText = v; return true; }
        if (k in target) { target[k] = v; return true; }
        op(OP.StyleSetProperty, h[0], h[1], 0, 0, 0, 0, cssPropName(k), v === null || v === undefined ? '' : String(v), '');
        t._attrs['style'] = op(OP.Attr, h[0], h[1], 0, 0, 0, 0, 'style') || '';
        return true;
      }
    });
    t._styleObj = p;
    return p;
  }
  function datasetOf(t) {
    if (t._datasetObj) return t._datasetObj;
    function attrName(k) {
      return 'data-' + String(k).replace(/[A-Z]/g, function (m) { return '-' + m.toLowerCase(); });
    }
    var p = new Proxy({}, {
      get: function (target, k) {
        if (typeof k === 'symbol') return undefined;
        var v = attrOf(t, attrName(k));
        return v === null ? undefined : v;
      },
      set: function (target, k, v) {
        if (typeof k === 'symbol') return true;
        setAttrOf(t, attrName(k), v === null || v === undefined ? '' : String(v));
        return true;
      },
      deleteProperty: function (target, k) {
        if (typeof k === 'symbol') return true;
        removeAttrOf(t, attrName(k));
        return true;
      },
      has: function (target, k) {
        if (typeof k === 'symbol') return false;
        return attrOf(t, attrName(k)) !== null;
      },
      ownKeys: function () {
        var out = [];
        for (var k in t._attrs) {
          if (k.indexOf('data-') === 0) {
            out.push(k.slice(5).replace(/-([a-z])/g, function (m, c) { return c.toUpperCase(); }));
          }
        }
        return out;
      },
      getOwnPropertyDescriptor: function (target, k) {
        if (typeof k === 'symbol') return undefined;
        var v = attrOf(t, attrName(k));
        if (v === null) return undefined;
        return { value: v, writable: true, enumerable: true, configurable: true };
      }
    });
    t._datasetObj = p;
    return p;
  }
  var ELEM_PROTO = {};
  def(ELEM_PROTO, 'nodeType', function () { return 1; });
  def(ELEM_PROTO, 'nodeName', function () { return this._tag.toUpperCase(); });
  def(ELEM_PROTO, 'tagName', function () { return this._tag.toUpperCase(); });
  def(ELEM_PROTO, 'localName', function () { return this._tag.toLowerCase(); });
  def(ELEM_PROTO, 'namespaceURI', function () { return 'http://www.w3.org/1999/xhtml'; });
  def(ELEM_PROTO, 'ownerDocument', function () { return docRef; });
  def(ELEM_PROTO, 'parentNode', function () { return this._parentH ? wrap(this._parentH) : null; });
  def(ELEM_PROTO, 'parentElement', function () { var p = this._parentH ? wrap(this._parentH) : null; return p && p.nodeType === 1 ? p : null; });
  def(ELEM_PROTO, 'childNodes', function () { return makeKidColl(this, false); });
  def(ELEM_PROTO, 'children', function () { return makeKidColl(this, true); });
  def(ELEM_PROTO, 'firstChild', function () { var k = this._kids; return k.length >= 2 ? wrap([k[0], k[1]]) : null; });
  def(ELEM_PROTO, 'lastChild', function () { var k = this._kids; return k.length >= 2 ? wrap([k[k.length - 2], k[k.length - 1]]) : null; });
  def(ELEM_PROTO, 'nextSibling', function () { return this._nextH ? wrap(this._nextH) : null; });
  def(ELEM_PROTO, 'previousSibling', function () { return this._prevH ? wrap(this._prevH) : null; });
  def(ELEM_PROTO, 'firstElementChild', function () { return firstElemChildFast(this, false); });
  def(ELEM_PROTO, 'lastElementChild', function () { return firstElemChildFast(this, true); });
  def(ELEM_PROTO, 'nextElementSibling', function () { var n = this.nextSibling; while (n && n.nodeType !== 1) n = n.nextSibling; return n; });
  def(ELEM_PROTO, 'previousElementSibling', function () { var n = this.previousSibling; while (n && n.nodeType !== 1) n = n.previousSibling; return n; });
  def(ELEM_PROTO, 'childElementCount', function () { return elemCountFast(this); });
  def(ELEM_PROTO, 'textContent', function () { var h = this._h; return op(OP.Text, h[0], h[1], 0) || ''; },
    function (v) { var h = this._h; op(OP.SetTextContent, h[0], h[1], 0, 0, 0, 0, v === null || v === undefined ? '' : String(v)); refreshOf(this); });
  def(ELEM_PROTO, 'innerText', function () { var h = this._h; return op(OP.InnerText, h[0], h[1]) || ''; },
    function (v) { var h = this._h; op(OP.SetInnerText, h[0], h[1], 0, 0, 0, 0, v === null || v === undefined ? '' : String(v)); refreshOf(this); });
  def(ELEM_PROTO, 'innerHTML', function () { var h = this._h; return op(OP.InnerHtml, h[0], h[1]) || ''; },
    function (v) { var h = this._h; op(OP.SetInnerHtml, h[0], h[1], 0, 0, 0, 0, v === null || v === undefined ? '' : String(v)); refreshOf(this); });
  def(ELEM_PROTO, 'outerHTML', function () { var h = this._h; return op(OP.OuterHtml, h[0], h[1]) || ''; },
    function (v) { var h = this._h; op(OP.SetOuterHtml, h[0], h[1], 0, 0, 0, 0, v === null || v === undefined ? '' : String(v)); refreshOf(this); });
  def(ELEM_PROTO, 'id', function () { return attrOf(this, 'id') || ''; }, function (v) { setAttrOf(this, 'id', v); });
  def(ELEM_PROTO, 'className', function () { return attrOf(this, 'class') || ''; }, function (v) { setAttrOf(this, 'class', v); });
  def(ELEM_PROTO, 'classList', function () { return classListOf(this); });
  def(ELEM_PROTO, 'style', function () { return styleOf(this); });
  def(ELEM_PROTO, 'attributes', function () { return attributesOf(this); });
  def(ELEM_PROTO, 'dataset', function () { return datasetOf(this); });
  def(ELEM_PROTO, 'isConnected', function () { var h = this._h; return !!op(OP.IsConnected, h[0], h[1]); });
  def(ELEM_PROTO, 'contentEditable', function () {
    var v = attrOf(this, 'contenteditable');
    return v === null ? 'inherit' : String(v);
  }, function (v) {
    setAttrOf(this, 'contenteditable', (v === null || v === undefined) ? 'inherit' : String(v));
  });
  def(ELEM_PROTO, 'hidden', function () { return attrOf(this, 'hidden') !== null; },
    function (v) { if (v) setAttrOf(this, 'hidden', ''); else removeAttrOf(this, 'hidden'); });
  def(ELEM_PROTO, 'title', function () { return attrOf(this, 'title') || ''; }, function (v) { setAttrOf(this, 'title', v); });
  def(ELEM_PROTO, 'href', function () { return attrOf(this, 'href'); }, function (v) { setAttrOf(this, 'href', v); });
  def(ELEM_PROTO, 'src', function () { return attrOf(this, 'src'); }, function (v) { setAttrOf(this, 'src', v); });
  def(ELEM_PROTO, 'rel', function () { return attrOf(this, 'rel') || ''; }, function (v) { setAttrOf(this, 'rel', v); });
  def(ELEM_PROTO, 'type', function () { return attrOf(this, 'type') || ''; }, function (v) { setAttrOf(this, 'type', v); });
  def(ELEM_PROTO, 'name', function () { return attrOf(this, 'name') || ''; }, function (v) { setAttrOf(this, 'name', v); });
  def(ELEM_PROTO, 'value', function () { return attrOf(this, 'value') || ''; }, function (v) { setAttrOf(this, 'value', v); });
  def(ELEM_PROTO, 'disabled', function () { return attrOf(this, 'disabled') !== null; },
    function (v) { if (v) setAttrOf(this, 'disabled', ''); else removeAttrOf(this, 'disabled'); });
  def(ELEM_PROTO, 'checked', function () { return attrOf(this, 'checked') !== null; },
    function (v) { if (v) setAttrOf(this, 'checked', ''); else removeAttrOf(this, 'checked'); });
  def(ELEM_PROTO, 'offsetParent', function () { return null; });
  // KYVELIX-W714A (W717A): DETERMINISTIC STUB GEOMETRY for the native realm.
  // WHY: this used to be all zeros (`offsetWidth/Height/client*/scroll*
  // = 0`, `getBoundingClientRect()` = a zero rect, `getClientRects()` = []).
  // That was invisible while the native realm never survived a page load (any
  // unknown property read fell back to the legacy shim, which serves the
  // W668A per-tag stub box). W710A made the realm survive, so puppeteer's
  // geometry contract started reading zeros: `boundingBox()` returns null when
  // `getClientRects().length === 0`, hence `page.click` →
  // "Node is either not clickable or not an Element",
  // `elementHandle.screenshot()` → "not visible or not an HTMLElement"
  // (measured: extraction+JSC puppeteer 34/35 → 30/35).
  // The extraction-mode contract is a DETERMINISTIC per-tag box (no layout is
  // run), so the native realm serves exactly that: inline `width`/`height` px
  // win, otherwise a per-tag size inside a viewport-wide block box. Cached per
  // wrapper per native mutation epoch (`reflEpoch`, bumped by every mutating
  // op) so a read is one object lookup in a geometry loop.
  var GEO_BLOCK = {
    div: 1, p: 1, h1: 1, h2: 1, h3: 1, h4: 1, h5: 1, h6: 1, section: 1, article: 1,
    main: 1, nav: 1, header: 1, footer: 1, aside: 1, ul: 1, ol: 1, li: 1, dl: 1,
    dt: 1, dd: 1, table: 1, thead: 1, tbody: 1, tr: 1, td: 1, th: 1, form: 1,
    fieldset: 1, figure: 1, blockquote: 1, pre: 1, body: 1, html: 1, center: 1,
    details: 1, summary: 1, menu: 1, hr: 1, address: 1, dialog: 1, canvas: 1,
  };
  // Per-tag overrides: replaced/atomic boxes get a plausible default so their
  // centre is inside the box (puppeteer clicks the centre of `getClientRects`).
  var GEO_W = {
    input: 200, textarea: 200, select: 120, button: 100, img: 300, video: 300,
    audio: 300, iframe: 300, embed: 300, object: 300, svg: 300, canvas: 300,
    table: 400, td: 100, th: 100, hr: 300,
  };
  var GEO_H = {
    input: 20, textarea: 60, select: 20, button: 30, img: 150, video: 150,
    audio: 30, iframe: 150, embed: 150, object: 150, svg: 150, canvas: 150,
    h1: 40, h2: 32, h3: 26, p: 20, li: 20, td: 20, th: 20, tr: 20, hr: 2,
  };
  function geoViewportW() {
    try {
      var w = I.__kyViewportW;
      if (typeof w === 'number' && w > 0) return w;
    } catch (_) {}
    // The prelude's window (`globalThis` here) carries the persona/emulated
    // viewport width as a plain number.
    try {
      var iw = globalThis.innerWidth;
      if (typeof iw === 'number' && iw > 0) return iw;
    } catch (_) {}
    return 1280;
  }
  function geoBox(el) {
    if (!el || el.nodeType !== 1) return { x: 0, y: 0, w: 0, h: 0 };
    var c = el._rc || (el._rc = Object.create(null));
    var g = c.geo;
    if (g && g.e === reflEpoch) return g.b;
    var w = -1, h = -1, st = attrOf(el, 'style'), m = null;
    if (st) {
      m = /(?:^|;)\s*width\s*:\s*([0-9.]+)px/i.exec(st);
      if (m) w = parseFloat(m[1]);
      m = /(?:^|;)\s*height\s*:\s*([0-9.]+)px/i.exec(st);
      if (m) h = parseFloat(m[1]);
    }
    var tag = String(el.localName || '').toLowerCase();
    var vw = geoViewportW();
    // A DECLARED `width:0px` stays 0 (a zero box reports no client rects, i.e.
    // "not visible"); only an absent declaration takes the per-tag default.
    // A block box spans the content width, capped so the box stays inside a
    // narrow viewport too (puppeteer intersects the box with the frame
    // viewport, and a box wider than the viewport would clip the click point).
    if (w < 0) w = GEO_W[tag] || (GEO_BLOCK[tag] ? Math.min(vw - 16, 800) : 100);
    if (h < 0) h = GEO_H[tag] || (GEO_BLOCK[tag] ? 20 : 16);
    if (w > vw - 8) w = vw - 8;
    if (!(w >= 0)) w = 0;
    if (!(h >= 0)) h = 0;
    var b = { x: 8, y: 8, w: w, h: h };
    c.geo = { e: reflEpoch, b: b };
    return b;
  }
  def(ELEM_PROTO, 'offsetWidth', function () { return geoBox(this).w; });
  def(ELEM_PROTO, 'offsetHeight', function () { return geoBox(this).h; });
  // KYVELIX-W710A: the remaining geometry IDL attributes follow the same
  // deterministic stub-geometry contract as offsetWidth/offsetHeight, so
  // `el.offsetTop` / `el.clientTop` reads no longer fail the native load.
  def(ELEM_PROTO, 'offsetTop', function () { return 0; });
  def(ELEM_PROTO, 'offsetLeft', function () { return 0; });
  def(ELEM_PROTO, 'clientTop', function () { return 0; });
  def(ELEM_PROTO, 'clientLeft', function () { return 0; });
  def(ELEM_PROTO, 'clientWidth', function () { return geoBox(this).w; });
  def(ELEM_PROTO, 'clientHeight', function () { return geoBox(this).h; });
  def(ELEM_PROTO, 'scrollWidth', function () { return geoBox(this).w; });
  def(ELEM_PROTO, 'scrollHeight', function () { return geoBox(this).h; });
  def(ELEM_PROTO, 'scrollTop', function () { return this._scrollTop || 0; }, function (v) { this._scrollTop = v; });
  def(ELEM_PROTO, 'scrollLeft', function () { return this._scrollLeft || 0; }, function (v) { this._scrollLeft = v; });
  ELEM_PROTO.getAttribute = function (n) { return attrOf(this, n); };
  ELEM_PROTO.setAttribute = function (n, v) { setAttrOf(this, n, v); };
  ELEM_PROTO.removeAttribute = function (n) { removeAttrOf(this, n); };
  ELEM_PROTO.hasAttribute = function (n) { return attrOf(this, n) !== null; };
  ELEM_PROTO.getAttributeNames = function () { var out = []; for (var k in this._attrs) out.push(k); return out; };
  ELEM_PROTO.hasAttributes = function () { for (var k in this._attrs) return true; return false; };
  ELEM_PROTO.getAttributeNode = function (n) { return attrNodeOf(this, n); };
  ELEM_PROTO.removeAttributeNode = function (a) {
    if (a && a.name !== undefined) { removeAttrOf(this, a.name); return a; }
    return null;
  };
  ELEM_PROTO.setAttributeNode = function (a) {
    if (a && a.name !== undefined) { setAttrOf(this, a.name, a.value === undefined ? '' : a.value); return a; }
    return null;
  };
  ELEM_PROTO.toggleAttribute = function (n, force) {
    var has = attrOf(this, n) !== null;
    var want = force === undefined ? !has : !!force;
    if (want) setAttrOf(this, n, ''); else removeAttrOf(this, n);
    return want;
  };
  ELEM_PROTO.querySelector = function (sel) { var h = this._h; return wrap(op(OP.QuerySelectorIn, h[0], h[1], 0, 0, 0, 0, String(sel))); };
  ELEM_PROTO.querySelectorAll = function (sel) { var h = this._h; return wrapList(op(OP.QuerySelectorAllIn, h[0], h[1], 0, 0, 0, 0, String(sel))); };
  ELEM_PROTO.getElementsByTagName = function (tg) { var h = this._h; return wrapList(op(OP.GetElementsByTagNameIn, h[0], h[1], 0, 0, 0, 0, String(tg))); };
  ELEM_PROTO.getElementsByClassName = function (cl) { var h = this._h; return wrapList(op(OP.GetElementsByClassNameIn, h[0], h[1], 0, 0, 0, 0, String(cl))); };
  ELEM_PROTO.matches = function (sel) {
    var h = this._h;
    if (typeof matchesFn === 'function') {
      try { return !!matchesFn(h[0], h[1], String(sel)); } catch (_) {}
    }
    var flat = op(OP.Select, h[0], h[1], 0, 0, 0, 0, String(sel));
    if (!flat) return false;
    for (var i = 0; i + 1 < flat.length; i += 2) if (flat[i] === h[0] && flat[i + 1] === h[1]) return true;
    return false;
  };
  ELEM_PROTO.closest = function (sel) {
    var h = this._h;
    if (typeof closestFn === 'function') {
      try {
        var r = closestFn(h[0], h[1], String(sel));
        return r ? wrap(r) : null;
      } catch (_) {}
    }
    var cur = this;
    while (cur && cur.nodeType === 1) {
      if (cur.matches(sel)) return cur;
      cur = cur.parentElement;
    }
    return null;
  };
  function appendFragmentChildren(parent, frag, ref) {
    var kids = frag._kids.slice();
    for (var i = 0; i + 1 < kids.length; i += 2) {
      var w = wrap([kids[i], kids[i + 1]]);
      if (!w) continue;
      if (ref) parent.insertBefore(w, ref); else parent.appendChild(w);
    }
    frag._kids = [];
    bumpKids(frag);
  }
  ELEM_PROTO.appendChild = function (c) {
    if (!c || !c._h) unsupported('appendChild(non-native)');
    if (c._nt === 11) { appendFragmentChildren(this, c, null); return c; }
    var h = this._h;
    op(OP.AppendChild, h[0], h[1], c._h[0], c._h[1]);
    detachCacheOf(c);
    this._kids.push(c._h[0], c._h[1]);
    bumpKids(this);
    c._parentH = h;
    // KYVELIX-W758A: a connected `<script>` starts here (async semantics).
    try { prepareInsertedScript(c); } catch (_) {}
    return c;
  };
  ELEM_PROTO.insertBefore = function (c, ref) {
    if (!c || !c._h) unsupported('insertBefore(non-native)');
    if (c._nt === 11) { appendFragmentChildren(this, c, ref); return c; }
    var h = this._h;
    var r = ref && ref._h ? ref._h : [0, 0];
    op(OP.InsertBefore, h[0], h[1], c._h[0], c._h[1], r[0], r[1]);
    detachCacheOf(c);
    insertKidAtOf(this, c._h, ref && ref._h ? ref._h : null);
    c._parentH = h;
    // KYVELIX-W758A: see appendChild.
    try { prepareInsertedScript(c); } catch (_) {}
    return c;
  };
  ELEM_PROTO.removeChild = function (c) {
    if (!c || !c._h) unsupported('removeChild(non-native)');
    var h = this._h;
    op(OP.RemoveChild, h[0], h[1], c._h[0], c._h[1]);
    removeKidOf(this, c._h);
    c._parentH = null;
    return c;
  };
  ELEM_PROTO.replaceChild = function (n, o) {
    if (!n || !n._h || !o || !o._h) unsupported('replaceChild(non-native)');
    var h = this._h;
    op(OP.ReplaceChild, h[0], h[1], n._h[0], n._h[1], o._h[0], o._h[1]);
    var kids = this._kids;
    for (var i = 0; i + 1 < kids.length; i += 2) {
      if (kids[i] === o._h[0] && kids[i + 1] === o._h[1]) { kids[i] = n._h[0]; kids[i + 1] = n._h[1]; break; }
    }
    bumpKids(this);
    o._parentH = null; n._parentH = h;
    // KYVELIX-W758A: see appendChild.
    try { prepareInsertedScript(n); } catch (_) {}
    return o;
  };
  ELEM_PROTO.remove = function () {
    var h = this._h;
    op(OP.Remove, h[0], h[1]);
    detachCacheOf(this);
    this._parentH = null;
  };
  ELEM_PROTO.append = function () {
    for (var i = 0; i < arguments.length; i++) {
      var n = arguments[i];
      if (!n || !n._h) { if (typeof n === 'string') n = docRef.createTextNode(n); else unsupported('append(non-native)'); }
      this.appendChild(n);
    }
  };
  ELEM_PROTO.prepend = function () {
    var f = this.firstChild;
    for (var i = 0; i < arguments.length; i++) {
      var n = arguments[i];
      if (!n || !n._h) { if (typeof n === 'string') n = docRef.createTextNode(n); else unsupported('prepend(non-native)'); }
      this.insertBefore(n, f);
    }
  };
  function hierarchyError(msg) {
    var E = globalThis.DOMException;
    if (typeof E === 'function') { try { return new E(msg, 'HierarchyRequestError'); } catch (_) {} }
    var e = new globalThis.Error(msg);
    e.name = 'HierarchyRequestError';
    return e;
  }
  ELEM_PROTO.replaceChildren = function () {
    // KYVELIX-W611A: one `ClearChildren` op (dom `clear_children`) instead of
    // a per-child `removeChild` loop (each was a host call + linear splice +
    // detach walk => O(N^2) for a wide list).
    // KYVELIX-W615A: validate EVERY argument BEFORE mutating so an invalid
    // call throws with NO mutation (W614A #7: W611A cleared first, then threw,
    // so `el.replaceChildren(el)` wiped the subtree before the error).
    var nodes = [];
    for (var i = 0; i < arguments.length; i++) {
      var n = arguments[i];
      if (!n || !n._h) {
        if (typeof n === 'string') { nodes.push(docRef.createTextNode(n)); continue; }
        unsupported('replaceChildren(non-native)');
      }
      if (n === this || (typeof n.contains === 'function' && n.contains(this))) {
        throw hierarchyError("Failed to execute 'replaceChildren' on 'Element': The new child element contains the parent.");
      }
      nodes.push(n);
    }
    // Deduplicate, keeping the last occurrence (spec "remove duplicate nodes").
    if (nodes.length > 1) {
      var seen = [], deduped = [];
      for (var d = nodes.length - 1; d >= 0; d--) {
        if (seen.indexOf(nodes[d]) === -1) { seen.push(nodes[d]); deduped.unshift(nodes[d]); }
      }
      nodes = deduped;
    }
    var old = kidsWrappedOf(this);
    var h = this._h;
    op(OP.ClearChildren, h[0], h[1]);
    this._kids = [];
    bumpKids(this);
    for (var k = 0; k < old.length; k++) old[k]._parentH = null;
    for (var j = 0; j < nodes.length; j++) this.appendChild(nodes[j]);
  };
  ELEM_PROTO.hasChildNodes = function () { return this._kids.length > 0; };
  ELEM_PROTO.contains = function (o) { var h = this._h; return !!(o && o._h && op(OP.Contains, h[0], h[1], o._h[0], o._h[1])); };
  ELEM_PROTO.getRootNode = function () { var p = this; while (p.parentNode) p = p.parentNode; return p; };
  ELEM_PROTO.insertAdjacentHTML = function (pos, html) { insertAdjacentHTMLOf(this, pos, html); };
  function insertAdjacentHTMLOf(t, pos, html) {
    pos = String(pos).toLowerCase();
    if (pos !== 'beforebegin' && pos !== 'afterbegin' && pos !== 'beforeend' && pos !== 'afterend') {
      throw new globalThis.SyntaxError("The value provided ('" + pos + "') is not one of 'beforeBegin', 'afterBegin', 'beforeEnd', or 'afterEnd'.");
    }
    var tmp = docRef.createElement('div');
    tmp.innerHTML = String(html);
    var parent, ref;
    if (pos === 'beforebegin') { parent = t.parentNode; ref = t; if (!parent) return; }
    else if (pos === 'afterbegin') { parent = t; ref = t.firstChild; }
    else if (pos === 'beforeend') { parent = t; ref = null; }
    else { parent = t.parentNode; ref = t.nextSibling; if (!parent) return; }
    while (tmp.firstChild) {
      if (ref) parent.insertBefore(tmp.firstChild, ref);
      else parent.appendChild(tmp.firstChild);
    }
  }
  ELEM_PROTO.addEventListener = function (ty, cb, o) { addEvOf(this, ty, cb, o); };
  ELEM_PROTO.removeEventListener = function (ty, cb, o) { remEvOf(this, ty, cb, o); };
  ELEM_PROTO.dispatchEvent = function (ev) { return dispatchEvOf(this, ev); };
  ELEM_PROTO.click = function () { return dispatchEvOf(this, new globalThis.Event('click', { bubbles: true, cancelable: true })); };
  // KYVELIX-W714A (W717A): FOCUS. `focus()`/`blur()` were no-ops and the
  // document's `activeElement` was a fixed `null`, so puppeteer's
  // page.focus/page.type (which focus through the ISOLATED realm) never moved
  // focus and cdp's `Input.insertText`/`dispatchKeyEvent` text delivery
  // (`document.activeElement.value = (…||'') + text`) wrote nothing:
  // `page.type`/`page.keyboard.type` returned "" — extraction+JSC puppeteer
  // 30/35 vs 34/35 with the legacy shim. The adapter serves every world of a
  // target from one JS realm (verified: a `Page.createIsolatedWorld` context
  // sees the same `document`/window + `I.__kyNativeDomActive`), so keeping the
  // state on the document object is cross-world correct, exactly like the
  // prelude's `doc.activeElement = el` in the legacy shim.
  // Events: the html "focus update steps" fire blur/focusout on the old
  // element and focus/focusin on the new one. The native dispatcher carries
  // them to the Rust listener registry (non-bubbling focus/blur, bubbling
  // focusin/focusout) — a throwing listener must never break the update, so
  // every dispatch is guarded.
  function focusFire(el, type, bubbles) {
    if (!el || el.nodeType !== 1) return;
    try {
      var C = globalThis.FocusEvent || globalThis.Event;
      var ev = new C(type, { bubbles: !!bubbles, cancelable: false, composed: true });
      dispatchEvOf(el, ev);
    } catch (_) {}
  }
  function docOf(el) {
    // The adapter's own document (`docRef`) is authoritative — `ownerDocument`
    // on a wrapper is itself a wrapper, and the focus state must live on the
    // object `document.activeElement` reads.
    if (docRef) return docRef;
    try { return (el && (el.ownerDocument || el._ownerDoc)) || null; } catch (_) { return null; }
  }
  function setActive(el) {
    var doc = docOf(el);
    if (!doc) return;
    var prev = doc._kyActiveEl || null;
    if (prev === el) {
      // Refocus on the already-focused element: no blur/focusout, focus and
      // focusin still fire (html focus update steps, `refocus`).
      focusFire(el, 'focus', false);
      focusFire(el, 'focusin', true);
      return;
    }
    if (prev && prev.nodeType === 1) {
      focusFire(prev, 'blur', false);
      focusFire(prev, 'focusout', true);
    }
    doc._kyActiveEl = (el && el.nodeType === 1) ? el : null;
    if (doc._kyActiveEl) {
      focusFire(el, 'focus', false);
      focusFire(el, 'focusin', true);
    }
  }
  ELEM_PROTO.focus = function () { setActive(this); };
  ELEM_PROTO.blur = function () {
    var doc = docOf(this);
    if (!doc) return;
    if ((doc._kyActiveEl || null) !== this) return;
    doc._kyActiveEl = null;
    focusFire(this, 'blur', false);
    focusFire(this, 'focusout', true);
  };
  ELEM_PROTO.scrollIntoView = function () {};
  // Deterministic stub box (see geoBox): puppeteer's `boundingBox()` returns
  // null when `getClientRects().length === 0` and `elementHandle.screenshot()`
  // reports "not visible" when the offset size is 0, so both must reflect the
  // same box the offset/client sizes report.
  ELEM_PROTO.getBoundingClientRect = function () {
    var b = geoBox(this);
    return { x: b.x, y: b.y, width: b.w, height: b.h, top: b.y, left: b.x, right: b.x + b.w, bottom: b.y + b.h };
  };
  ELEM_PROTO.getClientRects = function () {
    var b = geoBox(this);
    return (b.w > 0 && b.h > 0) ? [ELEM_PROTO.getBoundingClientRect.call(this)] : [];
  };
  // ---- KYVELIX-WKA4: ChildNode mixin (`after`/`before`/`replaceWith`) -----
  // WKA8 pinned nextjs.org's `<html id="__next_error__">` (70 chars) to
  // `TypeError: c.after is not a function` inside React 19's hydration commit:
  // these three ChildNode methods were absent from ELEM_PROTO and, post-load,
  // the Proxy get trap answers `undefined` for unlisted names, so the page's
  // own error boundary replaced the document. Implemented over the already
  // served ops (parentNode/insertBefore/remove/createTextNode) so a string
  // argument becomes a text node exactly like Chrome, and allowed so the
  // Proxy forwards them instead of hiding them.
  function childNodeList(args) {
    var out = [];
    for (var i = 0; i < args.length; i++) {
      var v = args[i];
      if (v && typeof v === 'object' && v.nodeType) out.push(v);
      else if (v !== null && v !== undefined) {
        out.push(docRef ? docRef.createTextNode(String(v)) : null);
      }
    }
    var keep = [];
    for (var j = 0; j < out.length; j++) if (out[j]) keep.push(out[j]);
    return keep;
  }
  function childNodeAfter() {
    var p = this.parentNode;
    if (!p) return;
    var ref = this.nextSibling;
    var ns = childNodeList(arguments);
    for (var i = 0; i < ns.length; i++) p.insertBefore(ns[i], ref);
  }
  function childNodeBefore() {
    var p = this.parentNode;
    if (!p) return;
    var ns = childNodeList(arguments);
    for (var i = 0; i < ns.length; i++) p.insertBefore(ns[i], this);
  }
  function childNodeReplaceWith() {
    var p = this.parentNode;
    if (!p) return;
    var ns = childNodeList(arguments);
    for (var i = 0; i < ns.length; i++) p.insertBefore(ns[i], this);
    this.remove();
  }
  ELEM_PROTO.after = childNodeAfter;
  ELEM_PROTO.before = childNodeBefore;
  ELEM_PROTO.replaceWith = childNodeReplaceWith;
  ELEM_PROTO.normalize = function () {};
  ELEM_PROTO._removeKid = function (hh) { removeKidOf(this, hh); };
  ELEM_PROTO._refresh = function () { refreshOf(this); };
  try { Object.setPrototypeOf(ELEM_PROTO, protoFor(1)); } catch (_) {}
  allow(['nodeType','nodeName','tagName','localName','namespaceURI','ownerDocument','parentNode','parentElement',
    'childNodes','children','firstChild','lastChild','nextSibling','previousSibling','firstElementChild',
    'lastElementChild','nextElementSibling','previousElementSibling','childElementCount','textContent','innerText',
    'innerHTML','outerHTML','id','className','classList','style','attributes','dataset','isConnected','hidden','contentEditable',
    'title','href','src','rel','type','name','value','disabled','checked','offsetWidth','offsetParent','offsetHeight','offsetTop','offsetLeft','clientTop','clientLeft','clientWidth',
    'clientHeight','scrollWidth','scrollHeight','scrollTop','scrollLeft','getAttribute','setAttribute','removeAttribute',
    'hasAttribute','getAttributeNames','hasAttributes','getAttributeNode','removeAttributeNode','setAttributeNode','toggleAttribute','querySelector','querySelectorAll','getElementsByTagName',
    'getElementsByClassName','matches','closest','appendChild','insertBefore','removeChild','replaceChild','remove',
    'append','prepend','replaceChildren','after','before','replaceWith','insertAdjacentHTML','hasChildNodes','contains','getRootNode','addEventListener','removeEventListener',
    'dispatchEvent','click','focus','blur','scrollIntoView','getBoundingClientRect','getClientRects','normalize']);
  // ---- KYVELIX-W710A: reflected IDL attributes on the native prototype -----
  // Before this, the ONLY reflected attributes the native realm served were the
  // hand-written id/className/title/hidden/style/dataset/... above. Every other
  // one (`el.lang`, `el.dir`, `el.tabIndex`, `el.translate`, `typeof
  // el.getContext`, ...) hit the fail-closed handler, threw
  // `native-dom unsupported` while `__kyNativeDomLoading` was set and made
  // `nativeLoad` return `__KY_NATIVE_FALLBACK__` -- i.e. the ENTIRE native realm
  // was discarded and the legacy shim rebuilt the world: measured on the W706A
  // mirror page, DCL 90-113 ms -> 421-571 ms and +40 MB RSS, pin-identical and
  // engine-side (page-side `performance.now()` around `.lang` = 0.0 ms).
  // Fix shape:
  //  * getters are BORROWED from the prelude's element class
  //    (`I.__kyvelix_kel_proto`, the single source of truth for reflection) so
  //    the native realm returns exactly the values the legacy shim would;
  //  * installed ONCE per realm on the shared prototype -- no per-tag interface
  //    synthesis and no per-instance descriptor work on access (reflected
  //    attributes are tag-independent: they read the wrap-metadata `_attrs`);
  //  * ancestor/style-derived values (`translate`) are memoized per wrapper per
  //    native mutation epoch instead of re-walking the tree on every read;
  //  * setters route through the native set/remove-attribute ops so the Rust
  //    document stays in sync (the prelude setters write `_attrs` directly,
  //    which is right for its own nodes and wrong for a native wrapper).
  var REFL_KEL = [
    ['lang', 's'], ['dir', 's'], ['translate', 't'], ['tabIndex', 'l'],
    ['accessKey', 's'], ['accessKeyLabel', 'g'], ['draggable', 'b'],
    ['spellcheck', 'b'], ['inert', 'b'], ['autofocus', 'b'], ['slot', 'a'],
    ['nonce', 'n'], ['role', 'a'],
    // ARIA string reflection (aria-* content attributes). The prelude installs
    // these from a data table whose setter goes through setAttribute /
    // removeAttribute, so the borrowed setter is exact for native wrappers.
    ['ariaBrailleLabel', 'a'], ['ariaBrailleRoleDescription', 'a'],
    ['ariaColCount', 'a'], ['ariaColIndex', 'a'], ['ariaColIndexText', 'a'],
    ['ariaColSpan', 'a'], ['ariaDescription', 'a'], ['ariaKeyShortcuts', 'a'],
    ['ariaLabel', 'a'], ['ariaLevel', 'a'], ['ariaPlaceholder', 'a'],
    ['ariaPosInSet', 'a'], ['ariaRelevant', 'a'], ['ariaRoleDescription', 'a'],
    ['ariaRowCount', 'a'], ['ariaRowIndex', 'a'], ['ariaRowIndexText', 'a'],
    ['ariaRowSpan', 'a'], ['ariaSetSize', 'a'], ['ariaValueMax', 'a'],
    ['ariaValueMin', 'a'], ['ariaValueNow', 'a'], ['ariaValueText', 'a']
  ];
  function reflAttrName(idl) {
    if (idl.indexOf('aria') !== 0) return idl.toLowerCase();
    return 'aria-' + idl.slice(4).toLowerCase();
  }
  // Assignment to a name the native realm only serves as a capability probe
  // (or not at all, for this tag) must keep pre-W710A behaviour: the handler's
  // set trap used to create an own expando. Defining an own property here does
  // the same without the trap falling through to a getter-only inherited
  // accessor (which throws a TypeError from inside the shim's strict code).
  function shadowProp(t, name, v) {
    try {
      Object.defineProperty(t, name, { value: v, writable: true, configurable: true, enumerable: true });
    } catch (_) {}
  }
  function installReflectedAttrs() {
    var kel = null;
    try { kel = I.__kyvelix_kel_proto || null; } catch (_) { kel = null; }
    if (!kel) return;
    var names = [];
    for (var i = 0; i < REFL_KEL.length; i++) {
      (function (idl, kind) {
        if (Object.prototype.hasOwnProperty.call(ELEM_PROTO, idl)) return;
        var d = null;
        try { d = Object.getOwnPropertyDescriptor(kel, idl); } catch (_) { d = null; }
        // Fail closed: a name the prelude does not reflect stays unsupported
        // (it keeps triggering the legacy fallback, exactly as before).
        if (!d || typeof d.get !== 'function') return;
        var attr = reflAttrName(idl);
        var rawGet = d.get;
        var getter = rawGet;
        if (kind === 't') {
          getter = function () {
            var c = this._rc || (this._rc = Object.create(null));
            var e = c.translate;
            if (e && e.e === reflEpoch) return e.v;
            var v = rawGet.call(this);
            c.translate = { e: reflEpoch, v: v };
            return v;
          };
        }
        var setter;
        if (kind === 's') setter = function (v) { setAttrOf(this, attr, v); };
        else if (kind === 'b') setter = function (v) {
          if (v) setAttrOf(this, attr, '');
          else removeAttrOf(this, attr);
        };
        else if (kind === 'l') setter = function (v) {
          var n = parseInt(String(v), 10);
          if (n !== n) removeAttrOf(this, attr);
          else setAttrOf(this, attr, String(n));
        };
        else if (kind === 't') setter = function (v) {
          if (v) removeAttrOf(this, attr);
          else setAttrOf(this, attr, 'no');
        };
        else if (kind === 'n') setter = function (v) { this._nonceValue = String(v); };
        else if (kind === 'g') setter = function (v) { shadowProp(this, idl, v); };
        else if (kind === 'a' && typeof d.set === 'function') setter = d.set;
        try {
          Object.defineProperty(ELEM_PROTO, idl, {
            get: getter,
            set: setter || undefined,
            configurable: true,
            // Match the prelude's own descriptors: class-body accessors are
            // non-enumerable, the table-installed ones (ARIA/role) enumerable.
            enumerable: !!d.enumerable
          });
          names.push(idl);
        } catch (_) {}
      })(REFL_KEL[i][0], REFL_KEL[i][1]);
    }
    allow(names);
  }
  try { installReflectedAttrs(); } catch (_) {}
  // KYVELIX-W712A: the long tail of the prelude's element class (styleSheet,
  // sheet, part, exportParts, popover, shadowRoot, htmlFor, sandbox, sizes,
  // relList, outerText, ...). Same borrowed-getter / mirrored-setter
  // machinery; a getter that cannot run on a native wrapper still fails
  // closed. `styleSheet` was the bbc.com fallback trigger measured in W712A.
  try {
    var kelTail = I.__kyvelix_kel_proto || null;
    if (kelTail) copyIfaceAccessors(kelTail, ELEM_PROTO, 'element');
  } catch (_) {}
  // ---- KYVELIX-W710A: canvas capability probes ----------------------------
  // `typeof el.getContext` was the most expensive swept read (520-646 ms) for
  // the same reason: the fail-closed handler nuked the native realm. Chrome
  // exposes these methods only on <canvas>, so serve the METHOD SHAPE from the
  // tag -- on every other tag the property simply does not exist (Chrome
  // answers `undefined`, so that is the correct value, not a fallback) -- and
  // keep fail-closed semantics for the call itself: invoking one throws
  // `unsupported`, so real 2D/WebGL work still takes the legacy shim exactly
  // as today.
  var CANVAS_METHODS = ['getContext', 'toDataURL', 'toBlob'];
  // Exactly the handler's own fail-closed rule for an unserved name: throw
  // during the native load attempt (=> legacy fallback), read as undefined
  // afterwards. Used where a sibling tag really does have the property.
  function missingProp(kind, k) {
    if (!I.__kyNativeDomLoading) {
      try { I.__kyNativeDomUnsupported = kind + '.' + k; } catch (_) {}
      return undefined;
    }
    unsupported(kind + '.' + k);
  }
  function tagOf(t) { return String(t._tag).toLowerCase(); }
  for (var cmi = 0; cmi < CANVAS_METHODS.length; cmi++) {
    (function (m) {
      def(ELEM_PROTO, m, function () {
        if (tagOf(this) !== 'canvas') return undefined;
        return function () { unsupported('canvas.' + m); };
      }, function (v) { shadowProp(this, m, v); });
      ALLOWED[m] = 1;
    })(CANVAS_METHODS[cmi]);
  }
  // canvas.width / canvas.height (REFL_TABLE "U" with dv 300/150): the
  // fingerprint-relevant pair, served from `_attrs` like the rest. Other tags
  // that really do have width/height IDL (img/video/iframe/…) keep the
  // fail-closed fallback so the legacy shim answers them; the rest answer
  // undefined exactly like Chrome.
  // ---- KYVELIX-W712A: per-tag reflected IDL surface -------------------------
  // W710A stopped the *global* reflected attributes from discarding the realm.
  // Profiling real sites (W712A) found the same fail-closed kill on the PER-TAG
  // reflected attributes, and it is the single most expensive defect measured
  // in extraction mode: `document.createElement('script').async = true` (an
  // ordinary pattern in every analytics loader) is `element.async=` ->
  // unsupported -> the whole native realm is discarded and the LEGACY JS
  // parser re-parses the page in JS. Measured (QJS, extraction, pin c4cde60d):
  // amazon.com js_load=46,016 ms / DCL 47,145 ms and bbc.com js_load=16,389 ms
  // / DCL 16,567 ms, both with exactly one reason line
  // `native-dom unsupported: element.async=`. Same page on the native path is
  // a Rust parse of the same HTML (84 ms on amazon's 1.39 MB).
  //
  // Fix shape (data-driven, no duplicated reflection table, no per-instance
  // work): build ONE prototype per tag, lazily, from the prelude's own
  // per-tag interface class (`I.HTML<Interface>Element`, the class the
  // prelude installs its REFL_TABLE onto):
  //   * reads borrow the prelude getter verbatim (identical values to the
  //     legacy shim, including URL resolution and enumerated defaults);
  //   * writes call the prelude setter (correct boolean/enumerated/URL
  //     semantics) and then MIRROR the `_attrs` diff into the native
  //     set/remove-attribute ops, so Rust stays in sync without duplicating
  //     any per-attribute rule;
  //   * a borrowed getter that throws on a native wrapper falls back to the
  //     fail-closed path, so an unserved case can never silently return a
  //     wrong value;
  //   * per-instance cost is unchanged: `Object.create(<cached tag proto>)`
  //     instead of `Object.create(ELEM_PROTO)`.
  var TAG2IFACE = {
    a: 'Anchor', area: 'Area', audio: 'Audio', base: 'Base', blockquote: 'Quote',
    body: 'Body', br: 'BR', button: 'Button', canvas: 'Canvas', caption: 'TableCaption',
    col: 'TableCol', colgroup: 'TableCol', data: 'Data', datalist: 'DataList',
    del: 'Mod', details: 'Details', dialog: 'Dialog', div: 'Div', dl: 'DList',
    embed: 'Embed', fieldset: 'FieldSet', form: 'Form', h1: 'Heading', h2: 'Heading',
    h3: 'Heading', h4: 'Heading', h5: 'Heading', h6: 'Heading', head: 'Head',
    hr: 'HR', html: 'Html', iframe: 'IFrame', img: 'Image', input: 'Input',
    ins: 'Mod', label: 'Label', legend: 'Legend', li: 'LI', link: 'Link',
    map: 'Map', menu: 'Menu', meta: 'Meta', meter: 'Meter', object: 'Object',
    ol: 'OList', optgroup: 'OptGroup', option: 'Option', output: 'Output',
    p: 'Paragraph', param: 'Param', picture: 'Picture', pre: 'Pre',
    progress: 'Progress', q: 'Quote', script: 'Script', select: 'Select',
    slot: 'Slot', source: 'Source', span: 'Span', style: 'Style', table: 'Table',
    tbody: 'TableSection', td: 'TableCell', template: 'Template',
    textarea: 'TextArea', tfoot: 'TableSection', th: 'TableCell',
    thead: 'TableSection', time: 'Time', title: 'Title', tr: 'TableRow',
    track: 'Track', ul: 'UList', video: 'Video'
  };
  var TAG_PROTO = Object.create(null);
  function ifaceProtoOf(tag) {
    var cap = TAG2IFACE[tag];
    if (!cap) return null;
    var nm = 'HTML' + cap + 'Element';
    var c = null;
    try {
      c = (typeof globalThis[nm] === 'function') ? globalThis[nm] : (I[nm] || null);
    } catch (_) { c = null; }
    return (c && c.prototype) ? c.prototype : null;
  }
  // Mirror the `_attrs` change a prelude setter made into the native ops.
  function mirrorAttrs(t, prev) {
    var cur = t._attrs, k;
    var srcChanged = false;
    for (k in cur) {
      if (cur[k] !== prev[k]) {
        try { setAttrOf(t, k, cur[k]); } catch (_) {}
        if (k === 'src') srcChanged = true;
      }
    }
    for (k in prev) {
      if (!(k in cur)) {
        try { removeAttrOf(t, k); } catch (_) {}
        if (k === 'src') srcChanged = true;
      }
    }
    // KYVELIX-W758A: `s = createElement('script'); parent.appendChild(s);
    // s.src = …` — html spec "prepare the script element" runs when the
    // element is already connected (W748A a5/b6, Chrome runs it, we did not).
    if (srcChanged && t && t._tag === 'script') {
      try { prepareInsertedScript(t); } catch (_) {}
    }
  }
  // Copy the accessor descriptors of a prelude interface prototype onto a
  // native prototype, mirroring writes into the native ops. Data-driven: the
  // prelude stays the single source of truth for reflection semantics, and a
  // borrowed getter that cannot run on a native wrapper falls back to the
  // fail-closed path instead of returning a wrong value.
  function copyIfaceAccessors(src, dst, kind) {
    var names = null;
    try { names = Object.getOwnPropertyNames(src); } catch (_) { names = null; }
    if (!names) return 0;
    var added = 0;
    for (var i = 0; i < names.length; i++) {
      (function (nm) {
        if (nm === 'constructor' || nm === 'then' || nm.charCodeAt(0) === 95) return;
        // Never overwrite an existing own property, and for a per-tag proto
        // keep ELEM_PROTO's hand-written hot accessors authoritative.
        if (Object.prototype.hasOwnProperty.call(dst, nm)) return;
        if (dst !== ELEM_PROTO && Object.prototype.hasOwnProperty.call(ELEM_PROTO, nm)) return;
        var d = null;
        try { d = Object.getOwnPropertyDescriptor(src, nm); } catch (_) { d = null; }
        if (!d || typeof d.get !== 'function') return;
        var rawGet = d.get, rawSet = (typeof d.set === 'function') ? d.set : null;
        var getter = function () {
          try { return rawGet.call(this); } catch (_) { return missingProp(kind, nm); }
        };
        var setter;
        if (rawSet) {
          setter = function (v) {
            var prev = {}, k;
            var cur = this._attrs;
            for (k in cur) prev[k] = cur[k];
            rawSet.call(this, v);          // prelude semantics (bool/enum/URL/...)
            mirrorAttrs(this, prev);       // ...then push the result to Rust
          };
        } else {
          setter = function (v) { shadowProp(this, nm, v); };
        }
        try {
          Object.defineProperty(dst, nm, {
            get: getter, set: setter, configurable: true, enumerable: !!d.enumerable
          });
          ALLOWED[nm] = 1;
          added++;
        } catch (_) {}
      })(names[i]);
    }
    return added;
  }
  function buildTagProto(tag) {
    var src = ifaceProtoOf(tag);
    if (!src) return ELEM_PROTO;
    var p = Object.create(ELEM_PROTO);
    var added = copyIfaceAccessors(src, p, 'element');
    if (added === 0) return ELEM_PROTO;
    return p;
  }
  // Tag-specific IDL the prelude does not reflect at all.
  var SVG_TAGS = {
    svg: 1, g: 1, path: 1, rect: 1, circle: 1, ellipse: 1, line: 1, polyline: 1,
    polygon: 1, text: 1, tspan: 1, textpath: 1, defs: 1, use: 1, symbol: 1,
    marker: 1, pattern: 1, clippath: 1, mask: 1, lineargradient: 1,
    radialgradient: 1, stop: 1, filter: 1, foreignobject: 1, image: 1,
    switch: 1, view: 1, desc: 1, metadata: 1, animate: 1,
    animatetransform: 1, animatemotion: 1, set: 1, mpath: 1, glyph: 1
  };
  // Minimal, Chrome-shaped SVG geometry surface. The prelude defines NONE of
  // these (grep: 0 hits), so today a page that probes them (`typeof
  // svg.createSVGRect` — the classic fingerprintjs SVG check) discarded the
  // native realm and re-parsed the document in JS (amazon.com: 12.1 s of
  // js_load for one probe). The values are the deterministic zero geometry the
  // engine already reports for every stub box.
  function svgMatrix() {
    return { a: 1, b: 0, c: 0, d: 1, e: 0, f: 0, inverse: function () { return svgMatrix(); },
      multiply: function () { return svgMatrix(); }, translate: function () { return svgMatrix(); },
      scale: function () { return svgMatrix(); }, scaleNonUniform: function () { return svgMatrix(); },
      rotate: function () { return svgMatrix(); }, flipX: function () { return svgMatrix(); },
      flipY: function () { return svgMatrix(); }, skewX: function () { return svgMatrix(); },
      skewY: function () { return svgMatrix(); } };
  }
  var SVG_EXTRAS = [
    ['createSVGRect', function () { return { x: 0, y: 0, width: 0, height: 0 }; }],
    ['createSVGPoint', function () { return { x: 0, y: 0, matrixTransform: function () { return { x: 0, y: 0 }; } }; }],
    ['createSVGMatrix', svgMatrix],
    ['createSVGTransform', function () { return { type: 1, matrix: svgMatrix(), angle: 0, setMatrix: function () {}, setTranslate: function () {}, setScale: function () {}, setRotate: function () {} }; }],
    ['createSVGTransformFromMatrix', function () { return { type: 1, matrix: svgMatrix(), angle: 0, setMatrix: function () {} }; }],
    ['getBBox', function () { return { x: 0, y: 0, width: 0, height: 0 }; }],
    ['getCTM', svgMatrix],
    ['getScreenCTM', svgMatrix],
    ['getTotalLength', function () { return 0; }],
    ['getPointAtLength', function () { return { x: 0, y: 0 }; }],
    ['getComputedTextLength', function () { return 0; }],
    ['getNumberOfChars', function () { return 0; }],
    ['getSubStringLength', function () { return 0; }],
    ['getStartPositionOfChar', function () { return { x: 0, y: 0 }; }],
    ['getEndPositionOfChar', function () { return { x: 0, y: 0 }; }],
    ['getExtentOfChar', function () { return { x: 0, y: 0, width: 0, height: 0 }; }],
    ['getRotationOfChar', function () { return 0; }],
    ['getCharNumAtPosition', function () { return -1; }]
  ];
  function installTagExtras(tag, p) {
    if (p === ELEM_PROTO) return;
    // script.async (html spec): the force-async flag is NOT a plain reflection
    // in the prelude (it has no `async` accessor anywhere), yet every
    // analytics/loader snippet assigns it — the exact W712A fallback trigger.
    if (tag === 'script' && !Object.prototype.hasOwnProperty.call(p, 'async')) {
      try {
        def(p, 'async', function () { return this._attrs['async'] !== undefined; },
          function (v) {
            if (v) setAttrOf(this, 'async', '');
            else removeAttrOf(this, 'async');
          });
        ALLOWED['async'] = 1;
      } catch (_) {}
    }
    if (SVG_TAGS[tag]) {
      for (var i = 0; i < SVG_EXTRAS.length; i++) {
        (function (nm, fn) {
          if (Object.prototype.hasOwnProperty.call(p, nm)) return;
          try {
            def(p, nm, function () { return fn; });
            ALLOWED[nm] = 1;
          } catch (_) {}
        })(SVG_EXTRAS[i][0], SVG_EXTRAS[i][1]);
      }
    }
    // Media capability probe (`video.canPlayType(...)` — the other classic
    // fingerprint/anti-bot check). The prelude method is a pure function of
    // the type string (it asks the media host fn), so borrowing it verbatim
    // keeps the native realm's codec answer identical to the legacy shim
    // (hard constraint 3) instead of discarding the realm.
    if (tag === 'video' || tag === 'audio') {
      var cp = null;
      try { var mp = ifaceProtoOf(tag); cp = mp ? mp.canPlayType : null; } catch (_) { cp = null; }
      if (typeof cp === 'function' && !Object.prototype.hasOwnProperty.call(p, 'canPlayType')) {
        try {
          def(p, 'canPlayType', function () { return cp; });
          ALLOWED['canPlayType'] = 1;
        } catch (_) {}
      }
    }
  }
  function tagProtoOf(tag) {
    tag = String(tag || '').toLowerCase();
    var p = TAG_PROTO[tag];
    if (p) return p;
    p = ELEM_PROTO;
    try { p = buildTagProto(tag); } catch (_) { p = ELEM_PROTO; }
    // Tags with no dedicated interface class of their own still need a
    // wrapper proto when they carry extras (SVG geometry surface, script.async).
    if (p === ELEM_PROTO && (tag === 'script' || SVG_TAGS[tag] === 1)) p = Object.create(ELEM_PROTO);
    try { installTagExtras(tag, p); } catch (_) {}
    TAG_PROTO[tag] = p;
    return p;
  }
  defHandlerProps(ELEM_PROTO);
  function makeElement(h, meta) {
    // KYVELIX-W712A: the per-tag interface prototype (cached per tag, built
    // once from the prelude's own class) — falls back to ELEM_PROTO.
    var t = Object.create(tagProtoOf(meta.tag));
    t._h = h; t._nt = 1;
    t._tag = meta.tag || '';
    t._attrs = attrsFromFlat(meta.attrs);
    t._kids = meta.kids ? meta.kids.slice() : [];
    t._parentH = meta.parent || null;
    t._prevH = meta.prev || null;
    t._nextH = meta.next || null;
    return new Proxy(t, ELEM_HANDLER);
  }
  var TEXT_PROTO = {};
  TEXT_PROTO.after = childNodeAfter;
  TEXT_PROTO.before = childNodeBefore;
  TEXT_PROTO.replaceWith = childNodeReplaceWith;
  def(TEXT_PROTO, 'nodeType', function () { return this._nt; });
  def(TEXT_PROTO, 'nodeName', function () { return this._nt === 8 ? '#comment' : '#text'; });
  def(TEXT_PROTO, 'data', function () { return this._text; },
    function (v) { var h = this._h; var s = v === null || v === undefined ? '' : String(v); op(OP.SetNodeValue, h[0], h[1], 0, 0, 0, 0, s); this._text = s; });
  def(TEXT_PROTO, 'nodeValue', function () { return this._text; },
    function (v) { var h = this._h; var s = v === null || v === undefined ? '' : String(v); op(OP.SetNodeValue, h[0], h[1], 0, 0, 0, 0, s); this._text = s; });
  def(TEXT_PROTO, 'textContent', function () { return this._text; },
    function (v) { var h = this._h; var s = v === null || v === undefined ? '' : String(v); op(OP.SetNodeValue, h[0], h[1], 0, 0, 0, 0, s); this._text = s; });
  def(TEXT_PROTO, 'ownerDocument', function () { return docRef; });
  def(TEXT_PROTO, 'parentNode', function () { return this._parentH ? wrap(this._parentH) : null; });
  def(TEXT_PROTO, 'parentElement', function () { var p = this._parentH ? wrap(this._parentH) : null; return p && p.nodeType === 1 ? p : null; });
  def(TEXT_PROTO, 'nextSibling', function () { return this._nextH ? wrap(this._nextH) : null; });
  def(TEXT_PROTO, 'previousSibling', function () { return this._prevH ? wrap(this._prevH) : null; });
  def(TEXT_PROTO, 'childNodes', function () { return []; });
  def(TEXT_PROTO, 'children', function () { return []; });
  def(TEXT_PROTO, 'firstChild', function () { return null; });
  def(TEXT_PROTO, 'lastChild', function () { return null; });
  TEXT_PROTO.hasChildNodes = function () { return false; };
  TEXT_PROTO.remove = function () {
    var h = this._h;
    op(OP.Remove, h[0], h[1]);
    if (this._parentH) { var pw = getWrapped(hkey(this._parentH)); if (pw && pw._removeKid) pw._removeKid(h); }
    this._parentH = null;
  };
  TEXT_PROTO.addEventListener = function (ty, cb, o) { addEvOf(this, ty, cb, o); };
  TEXT_PROTO.removeEventListener = function (ty, cb, o) { remEvOf(this, ty, cb, o); };
  TEXT_PROTO.dispatchEvent = function (ev) { return globalThis.EventTarget.prototype.dispatchEvent.call(this, ev); };
  TEXT_PROTO.getRootNode = function () { var p = this; while (p.parentNode) p = p.parentNode; return p; };
  TEXT_PROTO._refresh = function () { refreshOf(this); };
  try { Object.setPrototypeOf(TEXT_PROTO, protoFor(3)); } catch (_) {}
  allow(['nodeType','nodeName','data','nodeValue','textContent','ownerDocument','parentNode','parentElement',
    'nextSibling','previousSibling','childNodes','children','firstChild','lastChild','hasChildNodes','remove',
    'addEventListener','removeEventListener','dispatchEvent','getRootNode']);
  function makeText(h, meta) {
    var t = Object.create(TEXT_PROTO);
    t._h = h; t._nt = 3;
    t._text = meta && meta.text !== undefined ? meta.text : '';
    t._parentH = meta && meta.parent ? meta.parent : null;
    t._prevH = meta && meta.prev ? meta.prev : null;
    t._nextH = meta && meta.next ? meta.next : null;
    return new Proxy(t, TEXT_HANDLER);
  }
  function makeComment(h, meta) {
    var t = Object.create(TEXT_PROTO);
    t._h = h; t._nt = 8;
    t._text = meta && meta.text !== undefined ? meta.text : '';
    t._parentH = meta && meta.parent ? meta.parent : null;
    t._prevH = meta && meta.prev ? meta.prev : null;
    t._nextH = meta && meta.next ? meta.next : null;
    return new Proxy(t, COMMENT_HANDLER);
  }
  var FRAG_PROTO = {};
  def(FRAG_PROTO, 'nodeType', function () { return 11; });
  def(FRAG_PROTO, 'nodeName', function () { return '#document-fragment'; });
  def(FRAG_PROTO, 'ownerDocument', function () { return docRef; });
  def(FRAG_PROTO, 'parentNode', function () { return null; });
  def(FRAG_PROTO, 'childNodes', function () { return makeKidColl(this, false); });
  def(FRAG_PROTO, 'children', function () { return makeKidColl(this, true); });
  def(FRAG_PROTO, 'firstChild', function () { var k = this._kids; return k.length >= 2 ? wrap([k[0], k[1]]) : null; });
  def(FRAG_PROTO, 'lastChild', function () { var k = this._kids; return k.length >= 2 ? wrap([k[k.length - 2], k[k.length - 1]]) : null; });
  def(FRAG_PROTO, 'firstElementChild', function () { return firstElemChildFast(this, false); });
  def(FRAG_PROTO, 'lastElementChild', function () { return firstElemChildFast(this, true); });
  def(FRAG_PROTO, 'childElementCount', function () { return elemCountFast(this); });
  def(FRAG_PROTO, 'textContent', function () { var h = this._h; return op(OP.Text, h[0], h[1], 0) || ''; },
    function (v) { var h = this._h; op(OP.SetTextContent, h[0], h[1], 0, 0, 0, 0, v === null || v === undefined ? '' : String(v)); refreshOf(this); });
  def(FRAG_PROTO, 'innerHTML', function () { var h = this._h; return op(OP.InnerHtml, h[0], h[1]) || ''; },
    function (v) { var h = this._h; op(OP.SetInnerHtml, h[0], h[1], 0, 0, 0, 0, v === null || v === undefined ? '' : String(v)); refreshOf(this); });
  FRAG_PROTO.appendChild = function (c) {
    if (!c || !c._h) unsupported('fragment.appendChild');
    var h = this._h;
    op(OP.AppendChild, h[0], h[1], c._h[0], c._h[1]);
    this._kids.push(c._h[0], c._h[1]);
    c._parentH = h;
    return c;
  };
  FRAG_PROTO.insertBefore = function (c, ref) {
    if (!c || !c._h) unsupported('fragment.insertBefore');
    var h = this._h;
    var r = ref && ref._h ? ref._h : [0, 0];
    op(OP.InsertBefore, h[0], h[1], c._h[0], c._h[1], r[0], r[1]);
    insertKidAtOf(this, c._h, ref && ref._h ? ref._h : null);
    c._parentH = h;
    return c;
  };
  FRAG_PROTO.removeChild = function (c) {
    if (!c || !c._h) unsupported('fragment.removeChild');
    var h = this._h;
    op(OP.RemoveChild, h[0], h[1], c._h[0], c._h[1]);
    removeKidOf(this, c._h);
    c._parentH = null;
    return c;
  };
  FRAG_PROTO.querySelector = function (sel) { var h = this._h; return wrap(op(OP.QuerySelectorIn, h[0], h[1], 0, 0, 0, 0, String(sel))); };
  FRAG_PROTO.querySelectorAll = function (sel) { var h = this._h; return wrapList(op(OP.QuerySelectorAllIn, h[0], h[1], 0, 0, 0, 0, String(sel))); };
  FRAG_PROTO.getElementById = function (id) { var h = this._h; return wrap(op(OP.QuerySelectorIn, h[0], h[1], 0, 0, 0, 0, '#' + String(id))); };
  FRAG_PROTO.hasChildNodes = function () { return this._kids.length > 0; };
  FRAG_PROTO.addEventListener = function (ty, cb, o) { addEvOf(this, ty, cb, o); };
  FRAG_PROTO.removeEventListener = function (ty, cb, o) { remEvOf(this, ty, cb, o); };
  FRAG_PROTO.dispatchEvent = function (ev) { return globalThis.EventTarget.prototype.dispatchEvent.call(this, ev); };
  FRAG_PROTO._removeKid = function (hh) { removeKidOf(this, hh); };
  FRAG_PROTO._refresh = function () { refreshOf(this); };
  try { Object.setPrototypeOf(FRAG_PROTO, protoFor(11)); } catch (_) {}
  allow(['nodeType','nodeName','ownerDocument','parentNode','childNodes','children','firstChild','lastChild',
    'firstElementChild','lastElementChild','childElementCount','textContent','innerHTML','appendChild','insertBefore',
    'removeChild','querySelector','querySelectorAll','getElementById','hasChildNodes','addEventListener',
    'removeEventListener','dispatchEvent']);
  function makeFragment(h, meta) {
    var t = Object.create(FRAG_PROTO);
    t._h = h; t._nt = 11;
    t._kids = meta && meta.kids ? meta.kids.slice() : [];
    return new Proxy(t, FRAG_HANDLER);
  }
  var NODE_PROTO = {};
  def(NODE_PROTO, 'nodeType', function () { return this._nt; });
  def(NODE_PROTO, 'nodeName', function () { return this._tag || ''; });
  def(NODE_PROTO, 'nodeValue', function () { return this._text; });
  def(NODE_PROTO, 'textContent', function () { return this._text; });
  def(NODE_PROTO, 'ownerDocument', function () { return docRef; });
  def(NODE_PROTO, 'parentNode', function () { return this._parentH ? wrap(this._parentH) : null; });
  def(NODE_PROTO, 'nextSibling', function () { return this._nextH ? wrap(this._nextH) : null; });
  def(NODE_PROTO, 'previousSibling', function () { return this._prevH ? wrap(this._prevH) : null; });
  def(NODE_PROTO, 'childNodes', function () { return []; });
  NODE_PROTO.after = childNodeAfter;
  NODE_PROTO.before = childNodeBefore;
  NODE_PROTO.replaceWith = childNodeReplaceWith;
  NODE_PROTO.addEventListener = function (ty, cb, o) { addEvOf(this, ty, cb, o); };
  NODE_PROTO.removeEventListener = function (ty, cb, o) { remEvOf(this, ty, cb, o); };
  NODE_PROTO.dispatchEvent = function (ev) { return globalThis.EventTarget.prototype.dispatchEvent.call(this, ev); };
  allow(['nodeType','nodeName','nodeValue','textContent','ownerDocument','parentNode','nextSibling','previousSibling',
    'childNodes','after','before','replaceWith','addEventListener','removeEventListener','dispatchEvent']);
  function makeGeneric(h, meta) {
    var t = Object.create(NODE_PROTO);
    t._h = h; t._nt = meta.nt;
    t._tag = meta.tag || '';
    t._text = meta.text !== undefined ? meta.text : '';
    t._parentH = meta.parent || null;
    t._prevH = meta.prev || null;
    t._nextH = meta.next || null;
    return new Proxy(t, NODE_HANDLER);
  }
  var DOC_PROTO = {};
  def(DOC_PROTO, 'nodeType', function () { return 9; });
  def(DOC_PROTO, 'nodeName', function () { return '#document'; });
  def(DOC_PROTO, 'ownerDocument', function () { return null; });
  def(DOC_PROTO, 'parentNode', function () { return null; });
  def(DOC_PROTO, 'defaultView', function () { return globalThis; });
  def(DOC_PROTO, 'scrollingElement', function () { return wrap(op(OP.DocumentElement)); });
  def(DOC_PROTO, 'correspondingUseElement', function () { return null; });
  def(DOC_PROTO, 'localName', function () { return undefined; });
  def(DOC_PROTO, 'readyState', function () { return this._rs; },
    function (v) { this._rs = String(v); try { op(OP.SetReadyState, 0, 0, 0, 0, 0, 0, this._rs); } catch (_) {} });
  def(DOC_PROTO, 'title', function () { return op(OP.Title) || ''; },
    function (v) { op(OP.SetTitle, 0, 0, 0, 0, 0, 0, String(v)); });
  def(DOC_PROTO, 'cookie', function () { return op(OP.Cookie) || ''; },
    function (v) { op(OP.SetCookie, 0, 0, 0, 0, 0, 0, String(v)); });
  def(DOC_PROTO, 'URL', function () { return op(OP.Url) || this._url; });
  def(DOC_PROTO, 'documentURI', function () { return op(OP.Url) || this._url; });
  def(DOC_PROTO, 'baseURI', function () { return op(OP.BaseUrl) || op(OP.Url) || this._url; });
  def(DOC_PROTO, 'contentType', function () { return this._contentType || 'text/html'; });
  def(DOC_PROTO, 'documentElement', function () { return wrap(op(OP.DocumentElement)); });
  def(DOC_PROTO, 'head', function () { return wrap(op(OP.Head)); });
  // KYVELIX-W758A: during a head-phase parser script Chrome has not created
  // `<body>` yet, so `document.body` is null there (fixture b4).
  def(DOC_PROTO, 'body', function () { return headPhase ? null : wrap(op(OP.Body)); });
  def(DOC_PROTO, 'childNodes', function () { var de = wrap(op(OP.DocumentElement)); return de ? [de] : []; });
  def(DOC_PROTO, 'children', function () { var de = wrap(op(OP.DocumentElement)); return de ? [de] : []; });
  def(DOC_PROTO, 'firstChild', function () { return wrap(op(OP.DocumentElement)); });
  def(DOC_PROTO, 'lastChild', function () { return wrap(op(OP.DocumentElement)); });
  def(DOC_PROTO, 'firstElementChild', function () { return wrap(op(OP.DocumentElement)); });
  def(DOC_PROTO, 'lastElementChild', function () { return wrap(op(OP.DocumentElement)); });
  def(DOC_PROTO, 'childElementCount', function () { return op(OP.DocumentElement) ? 1 : 0; });
  def(DOC_PROTO, 'scripts', function () { return wrapList(op(OP.GetElementsByTagName, 0, 0, 0, 0, 0, 0, 'script')); });
  def(DOC_PROTO, 'forms', function () { return wrapList(op(OP.GetElementsByTagName, 0, 0, 0, 0, 0, 0, 'form')); });
  def(DOC_PROTO, 'images', function () { return wrapList(op(OP.GetElementsByTagName, 0, 0, 0, 0, 0, 0, 'img')); });
  def(DOC_PROTO, 'links', function () { return wrapList(op(OP.GetElementsByTagName, 0, 0, 0, 0, 0, 0, 'a')); });
  DOC_PROTO.hasFocus = function () { return true; };
  // KYVELIX-W758A: while a head-phase parser script runs, the only part of the
  // document Chrome has parsed is `<head>` (plus the html element), so the
  // document-level lookups are scoped to it (fixture a10: a head script's
  // `getElementById('report')` must be null). Outside that window the ops are
  // byte-identical to before.
  function headScopeH() {
    if (!headPhase) return null;
    try { return op(OP.Head) || null; } catch (_) { return null; }
  }
  function idSelectors(id) {
    var s = String(id);
    try {
      if (globalThis.CSS && typeof globalThis.CSS.escape === 'function') return '#' + globalThis.CSS.escape(s);
    } catch (_) {}
    return '#' + s;
  }
  DOC_PROTO.getElementById = function (id) {
    var hh = headScopeH();
    if (hh) return wrap(op(OP.QuerySelectorIn, hh[0], hh[1], 0, 0, 0, 0, idSelectors(id)));
    return wrap(op(OP.GetElementById, 0, 0, 0, 0, 0, 0, String(id)));
  };
  DOC_PROTO.querySelector = function (sel) {
    var hh = headScopeH();
    if (hh) return wrap(op(OP.QuerySelectorIn, hh[0], hh[1], 0, 0, 0, 0, String(sel)));
    return wrap(op(OP.QuerySelector, 0, 0, 0, 0, 0, 0, String(sel)));
  };
  DOC_PROTO.querySelectorAll = function (sel) {
    var hh = headScopeH();
    if (hh) return wrapList(op(OP.QuerySelectorAllIn, hh[0], hh[1], 0, 0, 0, 0, String(sel)));
    return wrapList(op(OP.QuerySelectorAll, 0, 0, 0, 0, 0, 0, String(sel)));
  };
  DOC_PROTO.getElementsByTagName = function (tg) {
    var hh = headScopeH();
    if (hh) return wrapList(op(OP.GetElementsByTagNameIn, hh[0], hh[1], 0, 0, 0, 0, String(tg)));
    return wrapList(op(OP.GetElementsByTagName, 0, 0, 0, 0, 0, 0, String(tg)));
  };
  DOC_PROTO.getElementsByClassName = function (cl) {
    var hh = headScopeH();
    if (hh) return wrapList(op(OP.GetElementsByClassNameIn, hh[0], hh[1], 0, 0, 0, 0, String(cl)));
    return wrapList(op(OP.GetElementsByClassName, 0, 0, 0, 0, 0, 0, String(cl)));
  };
  DOC_PROTO.getElementsByName = function (nm) {
    var hh = headScopeH();
    if (hh) return wrapList(op(OP.GetElementsByNameIn, hh[0], hh[1], 0, 0, 0, 0, String(nm)));
    return wrapList(op(OP.GetElementsByName, 0, 0, 0, 0, 0, 0, String(nm)));
  };
  DOC_PROTO.createElement = function (tag) { return wrap(op(OP.CreateElement, 0, 0, 0, 0, 0, 0, String(tag))); };
  DOC_PROTO.createElementNS = function (ns, tag) { return wrap(op(OP.CreateElementNs, 0, 0, 0, 0, 0, 0, String(tag), ns ? String(ns) : '')); };
  DOC_PROTO.createTextNode = function (data) { return wrap(op(OP.CreateTextNode, 0, 0, 0, 0, 0, 0, data === null || data === undefined ? '' : String(data))); };
  DOC_PROTO.createComment = function (data) { return wrap(op(OP.CreateComment, 0, 0, 0, 0, 0, 0, data === null || data === undefined ? '' : String(data))); };
  DOC_PROTO.createDocumentFragment = function () { return wrap(op(OP.CreateDocumentFragment)); };
  DOC_PROTO.addEventListener = function (ty, cb, o) { addEvOf(this, ty, cb, o); };
  DOC_PROTO.removeEventListener = function (ty, cb, o) { remEvOf(this, ty, cb, o); };
  DOC_PROTO.dispatchEvent = function (ev) { return globalThis.EventTarget.prototype.dispatchEvent.call(this, ev); };
  DOC_PROTO.hasChildNodes = function () { return !!op(OP.DocumentElement); };
  DOC_PROTO.getAnimations = function () { return []; };
  DOC_PROTO.elementFromPoint = function () { return null; };
  DOC_PROTO.elementsFromPoint = function () { return []; };
  // KYVELIX-W615A: spec-correct document.open/write/writeln/close.
  // W611A cleared head+body in open() and let write() implicitly open(), so an
  // inline `<script>document.write(...)</script>` (ads/analytics) WIPED the
  // page during parsing (W614A #13 HIGH), and close() during parse committed
  // the buffer as a whole new document via setContent (W614A #14 HIGH).
  // The reliable "actively parsing" signal is `I.__kyNativeDomLoading`, set
  // only while nativeLoad runs the page's scripts — a later `page.setContent`
  // runs OUTSIDE it. Behaviour:
  //   * during parse: open() is a no-op (never clears), write() FAILS CLOSED
  //     so the whole attempt falls back to the legacy shim (W653A), close()
  //     flushes nothing and never replaces the doc;
  //   * after load : open() clears (explicit re-open, sets readyState), write()
  //     buffers + inserts, close() hands the buffer to the setContent commit
  //     so scripts re-run (main doc only; frame realms never stash).
  DOC_PROTO.open = function () {
    if (I.__kyNativeDomLoading) {
      // Actively parsing: document.open() must not destroy the document.
      this._kyOpen = true;
      return this;
    }
    this._kyOpen = true;
    this._kyWriteBuf = '';
    try { this.readyState = 'loading'; } catch (_) {}
    try {
      var b = this.body, hd = this.head;
      if (b) b.replaceChildren();
      if (hd) hd.replaceChildren();
    } catch (_) {}
    return this;
  };
  DOC_PROTO.write = function () {
    var s = '';
    for (var i = 0; i < arguments.length; i++) s += String(arguments[i]);
    if (I.__kyNativeDomLoading) {
      // KYVELIX-W653A: document.write() during parsing inserts its text into
      // the parser's INPUT STREAM (html spec): the tokenizer re-processes it,
      // so markup split across calls, entity references and a script written
      // by a script only work through that splice. The native arena loader has
      // no such sink — W615A's stopgap (`insertAdjacentHTML('beforeend', s)`)
      // merely appends already-parsed markup, which leaves the page half-native
      // with WRONG written content and keeps __kyNativeDomActive on. The
      // faithful emulation is the legacy shim's `_parserWriteSink` splice, so
      // fail closed BEFORE any observable mutation (no insert, no buffer, no
      // implicit open): `unsupported()` records I.__kyNativeDomUnsupported,
      // which makes runScript() throw even when the PAGE CATCHES the host-fn
      // error (W537A caught-unsupported contract) → nativeLoad() returns
      // __KY_NATIVE_FALLBACK__ → cdp discards this realm and re-runs the page
      // exactly ONCE in a fresh legacy realm (W512A). W615A #13 stays fixed:
      // the discarded attempt's DOM dies with the realm, so the page is never
      // wiped and the legacy write splices correctly.
      unsupported('document.write');
    }
    if (!this._kyOpen) this.open();
    this._kyWriteBuf = (this._kyWriteBuf || '') + s;
    var target = this.body || this.documentElement;
    if (target && s) { try { target.insertAdjacentHTML('beforeend', s); } catch (_) {} }
    return undefined;
  };
  DOC_PROTO.writeln = function () {
    var s = '';
    for (var i = 0; i < arguments.length; i++) s += String(arguments[i]);
    this.write(s + '\n');
  };
  DOC_PROTO.close = function () {
    if (I.__kyNativeDomLoading) {
      // Actively parsing: there is nothing to flush — write() fails closed
      // (W653A), so no buffer was ever accumulated here, and the document must
      // not be replaced.
      this._kyOpen = false;
      this._kyWriteBuf = '';
      return undefined;
    }
    var buf = this._kyWriteBuf || '';
    var wasOpen = !!this._kyOpen;
    this._kyOpen = false;
    this._kyWriteBuf = '';
    if (wasOpen && buf && !I.__kyIsFrameRealm && this === globalThis.document &&
        typeof I.__kyvelix_document_close === 'function') {
      try { I.__kyvelix_document_close(buf); } catch (_) {}
    }
    return undefined;
  };
  DOC_PROTO.importNode = function () { unsupported('document.importNode'); };
  DOC_PROTO.adoptNode = function () { unsupported('document.adoptNode'); };
  DOC_PROTO.createEvent = function () { unsupported('document.createEvent'); };
  DOC_PROTO.getSelection = function () { unsupported('document.getSelection'); };
  DOC_PROTO.createRange = function () { unsupported('document.createRange'); };
  DOC_PROTO.createTreeWalker = function () { unsupported('document.createTreeWalker'); };
  DOC_PROTO.createNodeIterator = function () { unsupported('document.createNodeIterator'); };
  try { Object.setPrototypeOf(DOC_PROTO, globalThis.HTMLDocument ? globalThis.HTMLDocument.prototype : (globalThis.Document ? globalThis.Document.prototype : Object.prototype)); } catch (_) {}
  allow(['nodeType','nodeName','ownerDocument','parentNode','defaultView','localName','readyState','title','cookie',
    'all','URL','documentURI','baseURI','contentType','documentElement','head','body','childNodes','children','firstChild',
    'lastChild','firstElementChild','lastElementChild','childElementCount','scripts','forms','images','links',
    'hasFocus','getElementById','querySelector','querySelectorAll','getElementsByTagName','getElementsByClassName',
    'getElementsByName','createElement','createElementNS','createTextNode','createComment','createDocumentFragment',
    'addEventListener','removeEventListener','dispatchEvent','hasChildNodes','getAnimations','elementFromPoint',
    'elementsFromPoint','write','writeln','open','close','importNode','adoptNode','createEvent','getSelection',
    'createRange','createTreeWalker','createNodeIterator','doctype','compatMode','characterSet','charset','currentScript',
    'inputEncoding','referrer','domain','visibilityState','hidden','activeElement','styleSheets','adoptedStyleSheets',
    'fonts','implementation','documentMode','scrollingElement','correspondingUseElement']);
  defHandlerProps(DOC_PROTO);
  function own(o, k, v) {
    Object.defineProperty(o, k, { value: v, writable: true, configurable: true, enumerable: true });
  }
  function makeDocument(url, lastModified, contentType) {
    var d = Object.create(DOC_PROTO);
    d._rs = 'loading';
    d._isMainDoc = true;
    d._lastModifiedHeader = lastModified ? String(lastModified) : null;
    d._contentType = contentType ? String(contentType) : 'text/html';
    d._url = String(url || 'about:blank');
    d._characterSet = 'UTF-8';
    d._docType = 'html';
    d._kyParsedMetaEls = undefined;
    d._visibilityState = 'visible';
    d._hasFocus = true;
    own(d, 'currentScript', null);
    // KYVELIX-W549A: legacy HTMLAllCollection is falsy in modern browsers
    // (`!!document.all === false`, `typeof document.all === 'undefined'`);
    // Next.js/React feature-detects it during startup.
    own(d, 'all', undefined);
    own(d, 'doctype', null);
    own(d, 'compatMode', 'CSS1Compat');
    own(d, 'characterSet', 'UTF-8');
    own(d, 'charset', 'UTF-8');
    own(d, 'inputEncoding', 'UTF-8');
    own(d, 'referrer', '');
    own(d, 'domain', '');
    own(d, 'documentMode', undefined);
    own(d, 'visibilityState', 'visible');
    own(d, 'hidden', false);
    // KYVELIX-W714A (W717A): `activeElement` is the live focus target (body
    // when nothing is focused, like every browser) — see setActive() above.
    Object.defineProperty(d, 'activeElement', {
      configurable: true,
      enumerable: true,
      get: function () { return d._kyActiveEl || d.body || null; },
      set: function (v) { d._kyActiveEl = (v && v.nodeType === 1) ? v : null; },
    });
    own(d, 'styleSheets', []);
    own(d, 'adoptedStyleSheets', []);
    // KYVELIX-WKA23: page-realm `document.fonts` bridge (WKA17 §5). The native
    // document used to hand out a bare literal with only `ready`/`status` and
    // add/removeEventListener — no `add/delete/has/clear/check/load/forEach/
    // [Symbol.iterator]/size` — so font-loading/font-ready code (React 19's
    // preload path, next/font) saw a non-FontFaceSet object. Build the real
    // prelude FontFaceSet over a synthetic "already loaded" owner document so
    // `ready` resolves immediately (the native doc's own load event is not
    // guaranteed to fire). The minimal fallback keeps the same method shape if
    // the prelude class is unavailable.
    var __kyFonts = null;
    try {
      if (typeof globalThis.FontFaceSet === 'function') {
        __kyFonts = new globalThis.FontFaceSet(null, { readyState: 'complete', addEventListener: function () {}, removeEventListener: function () {} });
      }
    } catch (_) { __kyFonts = null; }
    if (!__kyFonts) {
      __kyFonts = {
        ready: Promise.resolve(), status: 'loaded', size: 0,
        add: function (face) { return this; },
        'delete': function () { return false; },
        has: function () { return false; },
        clear: function () {},
        check: function () { return true; },
        load: function () { return Promise.resolve([]); },
        forEach: function () {},
        values: function () { return [][Symbol.iterator](); },
        keys: function () { return [][Symbol.iterator](); },
        entries: function () { return [][Symbol.iterator](); },
        addEventListener: function () {},
        removeEventListener: function () {},
        dispatchEvent: function () { return true; },
      };
      try { Object.defineProperty(__kyFonts, Symbol.iterator, { value: function () { return [][Symbol.iterator](); }, configurable: true, writable: true }); } catch (_) {}
    }
    own(d, 'fonts', __kyFonts);
    own(d, 'implementation', { createHTMLDocument: function () { unsupported('createHTMLDocument'); }, createDocument: function () { unsupported('createDocument'); }, createDocumentType: function () { unsupported('createDocumentType'); }, hasFeature: function () { return true; } });
    return new Proxy(d, DOC_HANDLER);
  }
  function makeLoc(url) {
    var u = null;
    try { u = new globalThis.URL(String(url || 'about:blank')); } catch (_) {}
    return {
      href: u ? u.href : String(url || 'about:blank'),
      origin: u ? u.origin : 'null',
      protocol: u ? u.protocol : 'about:',
      host: u ? u.host : '',
      hostname: u ? u.hostname : '',
      port: u ? u.port : '',
      pathname: u ? u.pathname : 'blank',
      search: u ? u.search : '',
      hash: u ? u.hash : '',
      assign: function () {}, replace: function () {}, reload: function () {},
      toString: function () { return this.href; }
    };
  }
  var JS_SCRIPT_TYPES = { '':1, 'text/javascript':1, 'application/javascript':1,
    'application/ecmascript':1, 'text/ecmascript':1, 'application/x-javascript':1,
    'text/x-javascript':1, 'text/jscript':1, 'text/livescript':1,
    'text/x-ecmascript':1, 'module':1 };
  // KYVELIX-WKA4: how far into the page the native attempt got before it gave
  // up (diagnostics: "how late" a fail-closed name fires).
  var scriptRuns = 0;
  function specScriptUrls(html, baseUrl) {
    var out = [];
    var re = /<script\b[^>]*?\bsrc\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+))/gi;
    var m;
    while ((m = re.exec(html)) !== null) {
      var raw = m[1] !== undefined ? m[1] : (m[2] !== undefined ? m[2] : m[3]);
      if (!raw) continue;
      var abs;
      try { abs = new globalThis.URL(raw, baseUrl).href; } catch (_) { abs = raw; }
      if (out.indexOf(abs) < 0) out.push(abs);
    }
    return out;
  }
  function runScript(code, el, d, headish) {
    // KYVELIX-WKA4: "how late" — page-script counter for the fallback line.
    try { scriptRuns++; I.__kyNativeDomScripts = scriptRuns; } catch (_) {}
    var prev = d.currentScript;
    var prevHead = headPhase;
    d.currentScript = el || null;
    // KYVELIX-W758A: a parser-inserted, classic, non-async/defer `<script>`
    // that the parser reached inside `<head>` runs BEFORE `<body>` exists, so
    // `document.body` is null and `document.getElementById` cannot see body
    // elements (Chrome 131 fixtures a10/b4). The native arena is built before
    // any script runs, so without this flag the realm silently sees the whole
    // document and those two fixtures diverge.
    headPhase = !!headish;
    // KYVELIX-W537A: clear any stale marker before each script; after the
    // eval, a still-set marker means the page caught the host-fn error
    // itself — fail closed instead of continuing half-native.
    I.__kyNativeDomUnsupported = null;
    try {
      if (typeof I.__kyvelix_eval_script === 'function') I.__kyvelix_eval_script(String(code));
      else (0, eval)(String(code));
      if (I.__kyNativeDomUnsupported) {
        var w0 = I.__kyNativeDomUnsupported;
        I.__kyNativeDomUnsupported = null;
        throw unsupported(w0);
      }
    } catch (e) {
      if (e && e.__kyNativeUnsupported) throw e;
      if (I.__kyNativeDomUnsupported) {
        var w = I.__kyNativeDomUnsupported;
        I.__kyNativeDomUnsupported = null;
        throw unsupported(w);
      }
      try { console.error(e); } catch (_) {}
    } finally {
      headPhase = prevHead;
      d.currentScript = prev;
    }
  }
  // ---- KYVELIX-W758A: html "prepare the script element" for scripts the PAGE
  // creates. W748A/W751A: 12 of the 24 extraction-mode fixtures (a1-a6, a8, a9,
  // b1, b2, b5-b7) failed only because `document.createElement('script')` +
  // `s.src=…` + `parent.appendChild(s)` never ran in the NATIVE realm, while
  // the legacy shim and Chrome both ran them. The same loader pattern is what
  // YouTube's bundle uses, so this is a hydration prerequisite too.
  // Spec shape: the element is "started" at most once; a script inserted while
  // the parser is still running is async by default and therefore runs after
  // parsing (queued here and flushed at the end of nativeLoad); a script
  // inserted after load runs immediately; a `src` set on an already-connected
  // element starts it as well.
  var postParseScripts = [];
  var scriptPrepareDepth = 0;
  function scriptInHead(el) {
    var p = el.parentNode;
    while (p && p.nodeType === 1) {
      var ln = String(p._tag || '').toLowerCase();
      if (ln === 'head') return true;
      if (ln === 'body') return false;
      p = p.parentNode;
    }
    return false;
  }
  function scriptConnected(el) {
    try { var h = el._h; return !!op(OP.IsConnected, h[0], h[1]); } catch (_) { return false; }
  }
  function scriptTypeTag(el) {
    var ty = String((el._attrs && el._attrs['type']) || '').toLowerCase();
    var i = ty.indexOf(';');
    if (i >= 0) ty = ty.slice(0, i);
    return ty.replace(/^\s+|\s+$/g, '');
  }
  function scriptSrcOf(el) {
    var v = el._attrs ? el._attrs['src'] : undefined;
    return v === undefined ? '' : String(v);
  }
  function prepareInsertedScript(el) {
    if (!I.__kyNativeDomActive) return;
    if (!el || el._nt !== 1 || el._tag !== 'script') return;
    if (el._kyScriptStarted || el._kyScriptQueued) return;
    var type = scriptTypeTag(el);
    if (!JS_SCRIPT_TYPES[type]) return;
    // Modules keep the loader's existing (separate, import-scanning) handling.
    if (type === 'module') return;
    if (!scriptConnected(el)) return;
    // An INLINE script inserted with text runs synchronously at insertion
    // (Chrome), so it is never queued behind the parser. An empty inline
    // script is not started yet: `s = createElement('script'); append(s);
    // s.src = …` must still run when the src arrives (W748A a5/b6).
    var external = scriptSrcOf(el) !== '';
    if (!external) {
      var inline = null;
      try { inline = el.textContent; } catch (_) { inline = null; }
      if (!inline) return;
      runPreparedScript(el);
      return;
    }
    // A script inserted while the parser is still running is async by
    // default: it loads/executes after parsing (html spec), with `<body>`
    // present.
    el._kyScriptQueued = true;
    if (I.__kyNativeDomLoading) { postParseScripts.push(el); return; }
    runPreparedScript(el);
  }
  function runPreparedScript(el) {
    el._kyScriptQueued = false;
    if (el._kyScriptStarted) return;
    if (!scriptConnected(el)) return;
    var src = scriptSrcOf(el);
    var code = null;
    if (src !== '') {
      var abs;
      try { abs = op(OP.ResolveUrl, 0, 0, 0, 0, 0, 0, String(src)) || String(src); } catch (_) { abs = String(src); }
      var mode = (el._attrs && el._attrs['crossorigin'] !== undefined) ? 'cors' : 'no-cors';
      var resp = null;
      try {
        resp = I.__kyvelix_fetch_script_blocking(abs, mode, 0, (el._attrs && el._attrs['charset']) || '');
      } catch (_) { resp = null; }
      // A network error starts nothing and discards nothing: Chrome fires
      // `error` on the element and the page moves on.
      if (!resp || typeof resp.body !== 'string') { el._kyScriptStarted = true; return; }
      code = resp.body;
    } else {
      try { code = el.textContent; } catch (_) { code = null; }
      if (!code) return;
    }
    el._kyScriptStarted = true;
    if (!code) return;
    if (scriptPrepareDepth > 32) return;
    scriptPrepareDepth++;
    try { runScript(code, el, docRef, false); } finally { scriptPrepareDepth--; }
  }
  function nativeLoad(html, url, lastModified, scripting, contentType, referrerPolicy, csp, linkHeader) {
    // KYVELIX-WKA14: the realm surface the page's scripts will read must be in
    // place BEFORE the first byte of page JS runs in THIS realm (the world
    // setup patch in NATIVE_DOM_GATE_JS can fire before the prelude has
    // materialised the object, or not at all in a realm that was patched
    // earlier). Idempotent; no-ops when the surface is already correct.
    try { patchRealmSurfaces(); } catch (_) {}
    wrappers = new Map();
    rootedWrappers = new Map();
    rootCounts = new Map();
    nextWrapSweep = 2048;
    csCache = new Map();
    csFn = null;
    docRef = null;
    postParseScripts = [];
    scriptPrepareDepth = 0;
    scriptRuns = 0;
    I.__kyNativeDomScripts = 0;
    headPhase = false;
    I.__kyNativeDomUnsupported = null;
    // KYVELIX-WKA4: per-navigation degrade record (diagnostics only).
    degradedNames = [];
    I.__kyNativeDomDegraded = degradedNames;
    // KYVELIX-W512A: while the native attempt runs, any network host fn other
    // than the script fetch throws unsupported so the attempt fails closed
    // BEFORE observable external effects (fetch/XHR/beacon/ws/dict) occur.
    I.__kyNativeDomLoading = true;
    var d = makeDocument(url, lastModified, contentType);
    docRef = d;
    globalThis.document = d;
    var loc = makeLoc(url);
    try { Object.defineProperty(globalThis, 'location', { value: loc, writable: true, configurable: true }); }
    catch (_) { try { globalThis.location = loc; } catch (_) {} }
    try { globalThis.origin = loc.origin; } catch (_) {}
    try { I.__kyDocCsp = csp ? String(csp) : ''; } catch (_) {}
    var baseUrl = String(url || 'about:blank');
    var prefetch = Object.create(null);
    if (typeof I.__kyvelix_script_prefetch === 'function') {
      var urls = specScriptUrls(String(html), baseUrl);
      for (var i = 0; i < urls.length; i++) {
        try { var id = I.__kyvelix_script_prefetch(urls[i]); if (id) prefetch[urls[i]] = id; } catch (_) {}
      }
    }
    var origFetch = globalThis.fetch, origXHR = globalThis.XMLHttpRequest;
    globalThis.fetch = function () { unsupported('fetch'); };
    globalThis.XMLHttpRequest = function () { unsupported('XMLHttpRequest'); };
    try {
      var flat = op(OP.QuerySelectorAll, 0, 0, 0, 0, 0, 0, 'script');
      var scripts = wrapList(flat);
      var deferQ = [];
      for (var si = 0; si < scripts.length; si++) {
        var el = scripts[si];
        var type = String(el.getAttribute('type') || '').toLowerCase().split(';')[0].trim();
        // KYVELIX-W537A: only JavaScript MIME types (and module) execute;
        // text/template, application/json, importmap etc. are data blocks.
        if (!JS_SCRIPT_TYPES[type]) continue;
        var isModule = type === 'module';
        var src = el.getAttribute('src');
        var code = null;
        if (src) {
          var abs = op(OP.ResolveUrl, 0, 0, 0, 0, 0, 0, String(src)) || String(src);
          var mode = el.hasAttribute('crossorigin') ? 'cors' : 'no-cors';
          var pid = prefetch[abs] || 0;
          var resp = null;
          try { resp = I.__kyvelix_fetch_script_blocking(abs, mode, pid, el.getAttribute('charset') || ''); } catch (_) { resp = null; }
          if (!resp) continue;
          code = resp.body;
        } else {
          code = el.textContent;
        }
        if (!code) continue;
        if (isModule) {
          if (/\bimport\s/.test(code)) unsupported('module import');
          code = code.replace(/\bexport\s+(default\s+)?/g, '');
        }
        if (el.hasAttribute('defer') && !el.hasAttribute('async')) {
          deferQ.push({ code: code, el: el });
          continue;
        }
        // KYVELIX-W758A: a classic, non-async/defer script the parser reached
        // in `<head>` runs before `<body>` exists (Chrome).
        var headish = false;
        if (!isModule) {
          try { headish = !el.hasAttribute('async') && scriptInHead(el); } catch (_) { headish = false; }
        }
        runScript(code, el, d, headish);
      }
      for (var di = 0; di < deferQ.length; di++) runScript(deferQ[di].code, deferQ[di].el, d, false);
      // KYVELIX-W758A: scripts the page inserted while the parser was running
      // are async by default — they run after parsing (html spec), with the
      // full document available, before DCL.
      for (var pi = 0; pi < postParseScripts.length; pi++) {
        try { runPreparedScript(postParseScripts[pi]); } catch (_) {}
      }
      postParseScripts = [];
    } finally {
      globalThis.fetch = origFetch;
      globalThis.XMLHttpRequest = origXHR;
      I.__kyNativeDomLoading = false;
    }
    d._lastModifiedHeader = lastModified ? String(lastModified) : null;
    if (I.__kyNativeDomUnsupported) {
      var wf = I.__kyNativeDomUnsupported;
      I.__kyNativeDomUnsupported = null;
      throw unsupported(wf);
    }
    return '[]';
  }
  var origLoad = I.__kyvelix_load_document;
  I.__kyvelix_load_document = function (html, url, lastModified, scripting, contentType, referrerPolicy, csp, linkHeader) {
    if (!I.__kyNativeDomActive) return origLoad.apply(this, arguments);
    try {
      return nativeLoad(html, url, lastModified, scripting, contentType, referrerPolicy, csp, linkHeader);
    } catch (e) {
      // KYVELIX-W512A: fail closed on ANY native-load failure (unsupported
      // marker OR a non-unsupported error) so cdp discards the realm and runs
      // the legacy shim load instead of leaving __native_dom_ok=true with no
      // scripts executed.
      if ((e && e.__kyNativeUnsupported) || I.__kyNativeDomUnsupported) {
        I.__kyNativeDomFallback = String((e && e.message) || I.__kyNativeDomUnsupported || 'unsupported');
      } else {
        try { I.__kyNativeDomError = String((e && e.stack) || e); } catch (_) {}
        I.__kyNativeDomFallback = 'native-load-error: ' + String((e && e.message) || e);
      }
      I.__kyNativeDomUnsupported = null;
      I.__kyNativeDomLoading = false;
      return '__KY_NATIVE_FALLBACK__';
    }
  };
  var origDcl = I.__kyvelix_dcl;
  I.__kyvelix_dcl = function () {
    if (!I.__kyNativeDomActive) return origDcl.apply(this, arguments);
    var d = globalThis.document;
    setTimeout(function () {
      d.readyState = 'interactive';
      try { I.__evDispatch(d, new globalThis.Event('readystatechange', { bubbles: false, cancelable: false }), true); } catch (e) { try { console.error(e); } catch (_) {} }
      try { I.__evDispatch(d, new globalThis.Event('DOMContentLoaded', { bubbles: true, cancelable: false }), true); } catch (e) { try { console.error(e); } catch (_) {} }
      if (typeof I.__kyvelix_queue_task === 'function') {
        I.__kyvelix_queue_task(function () {
          d.readyState = 'complete';
          try { I.__evDispatch(d, new globalThis.Event('readystatechange', { bubbles: false, cancelable: false }), true); } catch (e) {}
          try { I.__evDispatch(d, new globalThis.Event('load', { bubbles: false, cancelable: false }), true); } catch (e) {}
          try { I.__evDispatch(d, new globalThis.PageTransitionEvent('pageshow', { bubbles: true, cancelable: true, persisted: false }), true); } catch (e) {}
        });
      }
    }, 0);
  };
  var origGCS = globalThis.getComputedStyle;
  function defaultDisplay(el) {
    var t = '';
    try { t = String(el.localName || '').toLowerCase(); } catch (_) {}
    if (t === 'span' || t === 'a' || t === 'b' || t === 'i' || t === 'em' || t === 'strong' || t === 'img' || t === 'input' || t === 'button' || t === 'label' || t === 'select' || t === 'textarea' || t === 'code' || t === 'small' || t === 'sub' || t === 'sup') return 'inline';
    return 'block';
  }
  globalThis.getComputedStyle = function (el, pseudo) {
    if (el && el._h) {
      var k = hkey(el._h);
      var r = csCache.get(k);
      if (r === undefined) {
        r = null;
        if (!csFn) csFn = I.__kyvelix_dom_computed_style || globalThis.__kyvelix_dom_computed_style || null;
        if (typeof csFn === 'function') {
          try { r = csFn(el._h[0], el._h[1]); } catch (_) { r = null; }
        }
        csCache.set(k, r);
      }
      var disp = (r && r.display) || defaultDisplay(el);
      var vis = (r && r.visibility) || 'visible';
      var ln = '';
      try { ln = String(el.localName || '').toLowerCase(); } catch (_) {}
      if (disp === 'none' && (ln === 'head' || ln === 'title' || ln === 'meta' || ln === 'link' || ln === 'style' || ln === 'script')) disp = 'inline';
      try { if (el.hasAttribute && el.hasAttribute('hidden')) disp = 'none'; } catch (_) {}
      var rkeys = r ? Object.keys(r) : [];
      var base = {
        display: disp, visibility: vis,
        getPropertyValue: function (p) {
          p = String(p).toLowerCase();
          if (p === 'display') return disp;
          if (p === 'visibility') return vis;
          return (r && r[p]) || '';
        },
        getPropertyPriority: function () { return ''; },
        length: rkeys.length, item: function (i) { return rkeys[i | 0] || ''; }
      };
      return new Proxy(base, {
        get: function (target, k) {
          if (typeof k === 'symbol') return Reflect.get(target, k, target);
          if (k in target) return Reflect.get(target, k, target);
          var p = String(k).replace(/[A-Z]/g, function (m) { return '-' + m.toLowerCase(); });
          if (p === 'display') return disp;
          if (p === 'visibility') return vis;
          return (r && r[p]) || '';
        }
      });
    }
    return origGCS ? origGCS.call(globalThis, el, pseudo) : null;
  };
  I.__kyNativeDomReset = function () {
    wrappers = new Map();
    rootedWrappers = new Map();
    rootCounts = new Map();
    nextWrapSweep = 2048;
    csCache = new Map();
    csFn = null;
    docRef = null;
  };
})();
"##;
