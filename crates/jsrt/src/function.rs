//! Host function registration — Rust closures callable from JS.
//!
//! Closures are stored in a global registry indexed by an id passed through
//! `JS_NewCFunctionData`. v1 keeps registry entries alive until `Context`
//! drop unregisters everything for that context (per-context ids tracked).
//!
//! KYVELIX-W470A: hot-path fast path — a per-thread direct-mapped cache of
//! `Weak` closure handles keyed by (context, id, kind) removes the two
//! global-registry mutex locks + HashMap lookups per host call; the
//! engine-agnostic trampoline builds `Box<dyn JsValueHandle>` arguments
//! directly from the JS argv (one dup per arg, no intermediate Vec<JsValue>
//! or second dup), and small argument lists use stack arrays.

use std::collections::HashMap;
use std::ffi::CString;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use serde_json::Value as Json;

use crate::context::Context;
use crate::ffi;
use crate::value::JsValue;

/// Host function signature: receives the raw calling context and the JS
/// arguments; returns a JSON-representable value or an error message
/// (thrown as `InternalError` in JS).
///
/// Stored as `Arc` so trampolines can clone the closure out of the
/// registry and call it WITHOUT holding the registry lock (the closure
/// may re-enter host functions, e.g. `$262.evalScript("$262.gc()")`).
type HostFnDyn = dyn Fn(&mut Context, &[JsValue]) -> Result<Json, String> + Send + Sync + 'static;
pub type HostFn = Arc<HostFnDyn>;

/// Error channel for [`HostFnJs`]: either a JS exception is already
/// pending on the context (propagate it verbatim) or throw a fresh
/// `InternalError` with a message.
#[derive(Debug, Clone)]
pub enum HostJsError {
    /// A JS exception is pending on the context — the trampoline returns
    /// the exception marker so QuickJS surfaces the original error.
    Pending,
    /// Throw an `InternalError` with this message.
    Message(String),
}

/// Host function signature with live-JS semantics: returns an owned
/// `JsValue` to the caller and can propagate pending JS exceptions
/// verbatim (used by host hooks that evaluate scripts, e.g. Test262's
/// `$262.evalScript`).
type HostFnJsDyn = dyn Fn(&mut Context, &[JsValue]) -> Result<JsValue, HostJsError> + Send + Sync + 'static;
pub type HostFnJs = Arc<HostFnJsDyn>;

/// Engine-agnostic host function (the cdp path): receives the seam context
/// and boxed value handles, returns JSON.
type EngineFnDyn = dyn Fn(
        &mut dyn crate::engine::JsContextHandle,
        &[Box<dyn crate::engine::JsValueHandle>],
    ) -> Result<Json, String>
    + Send
    + Sync
    + 'static;
pub type EngineHostFn = Arc<EngineFnDyn>;

/// Engine-agnostic live-JS host function (`register_fn_js`).
type EngineFnJsDyn = dyn Fn(
        &mut dyn crate::engine::JsContextHandle,
        &[Box<dyn crate::engine::JsValueHandle>],
    ) -> Result<Box<dyn crate::engine::JsValueHandle>, String>
    + Send
    + Sync
    + 'static;
pub type EngineHostFnJs = Arc<EngineFnJsDyn>;

struct Registry {
    next_id: i32,
    fns: HashMap<i32, (usize /*ctx*/, HostFn)>,
    /// `register_fn_js` closures, keyed by the same id space.
    fns_js: HashMap<i32, (usize /*ctx*/, HostFnJs)>,
    /// Engine-agnostic closures (cdp path).
    fns_engine: HashMap<i32, (usize /*ctx*/, EngineHostFn)>,
    fns_js_engine: HashMap<i32, (usize /*ctx*/, EngineHostFnJs)>,
    /// KYVELIX-W470A: diagnostic names for the opt-in profiler.
    names: HashMap<i32, String>,
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
/// Bumped on every register/unregister so thread-local cache entries from a
/// previous registry state are never reused.
static REGISTRY_GEN: AtomicU64 = AtomicU64::new(1);

/// KYVELIX-W634A: process-wide interned host-fn names.
///
/// A page registers ~186 host fns per realm and a page with `<iframe>`s has
/// one realm per frame, so the same ~186 names were re-allocated for every
/// realm: `CString::new(name)` on the QuickJS path and `Arc::from(name)` (the
/// per-realm `host_fns` map key) on the JSC path. The names are page-stable,
/// so one `Arc<str>` + one `Arc<CString>` per distinct name is enough — the
/// interner returns cheap clones and the registrations stop allocating.
///
/// Bounded: only names that were actually registered are stored, and the map
/// stops interning past [`NAME_INTERN_MAX`] (a pathological page cannot grow
/// it without bound). Never a correctness dependency — a miss just allocates.
const NAME_INTERN_MAX: usize = 4096;

struct InternedName {
    arc: Arc<str>,
    cstring: Arc<CString>,
}

static NAME_INTERN: OnceLock<Mutex<HashMap<Arc<str>, Arc<InternedName>>>> = OnceLock::new();

fn name_intern() -> &'static Mutex<HashMap<Arc<str>, Arc<InternedName>>> {
    NAME_INTERN.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Intern one host-fn name: returns the shared `(Arc<str>, Arc<CString>)`.
///
/// `Arc<str>: Borrow<str>`, so the lookup takes the caller's `&str` without
/// allocating a key; a poisoned lock or an over-cap map degrades to a fresh
/// allocation (registration never fails because of the interner). `None` means
/// the name is not a valid C string — the caller keeps its own error path.
fn intern_host_fn_name(name: &str) -> Option<(Arc<str>, Arc<CString>)> {
    if let Ok(guard) = name_intern().lock() {
        if let Some(hit) = guard.get(name) {
            return Some((Arc::clone(&hit.arc), Arc::clone(&hit.cstring)));
        }
    }
    let cstring = CString::new(name).ok()?;
    let entry = Arc::new(InternedName {
        arc: Arc::from(name),
        cstring: Arc::new(cstring),
    });
    if let Ok(mut guard) = name_intern().lock() {
        if guard.len() < NAME_INTERN_MAX {
            guard.insert(Arc::clone(&entry.arc), Arc::clone(&entry));
        }
    }
    Some((Arc::clone(&entry.arc), Arc::clone(&entry.cstring)))
}

/// Interned `Arc<str>` form (the JSC per-realm `host_fns` map key).
#[allow(dead_code)]
pub(crate) fn intern_host_fn_arc(name: &str) -> Arc<str> {
    match intern_host_fn_name(name) {
        Some((arc, _)) => arc,
        None => Arc::from(name),
    }
}

/// Interned `Arc<CString>` form (the QuickJS `JS_DefinePropertyValueStr` name).
///
/// The error text is byte-identical to the `CString::new(name)` it replaces.
#[allow(dead_code)]
pub(crate) fn intern_host_fn_cstring(name: &str) -> Result<Arc<CString>, String> {
    match intern_host_fn_name(name) {
        Some((_, cstring)) => Ok(cstring),
        None => Err("invalid function name".to_string()),
    }
}

fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| {
        Mutex::new(Registry {
            next_id: 1,
            fns: HashMap::new(),
            fns_js: HashMap::new(),
            fns_engine: HashMap::new(),
            fns_js_engine: HashMap::new(),
            names: HashMap::new(),
        })
    })
}

/// KYVELIX-W697A: diagnostic count of live host-fn registry entries across
/// every registration flavour (raw, JS, engine, engine-JS).
///
/// A closed world must leave this at its pre-world baseline: `Context::drop`
/// unregisters everything the context registered. A create/close soak that
/// grows this count is a leaked world (the closures keep the context's
/// captured state — documents, adapters, realms — alive).
#[doc(hidden)]
pub fn registered_host_fn_count() -> usize {
    registry()
        .lock()
        .map(|g| g.fns.len() + g.fns_js.len() + g.fns_engine.len() + g.fns_js_engine.len())
        .unwrap_or(0)
}

#[derive(Clone)]
enum CachedEntry {
    Fn(Weak<HostFnDyn>),
    Js(Weak<HostFnJsDyn>),
    Engine(Weak<EngineFnDyn>),
    JsEngine(Weak<EngineFnJsDyn>),
}

#[derive(Clone)]
struct CacheSlot {
    gen: u64,
    ctx: usize,
    id: i32,
    kind: u8,
    entry: Option<CachedEntry>,
}

impl Default for CacheSlot {
    fn default() -> Self {
        Self {
            gen: 0,
            ctx: 0,
            id: 0,
            kind: 0,
            entry: None,
        }
    }
}

thread_local! {
    static FN_CACHE: std::cell::RefCell<Vec<CacheSlot>> = std::cell::RefCell::new(Vec::new());
}

/// Look up a host closure by (ctx, id, kind). Cache hits avoid the global
/// registry mutex entirely; misses populate a `Weak` handle (never keeps a
/// closure alive past unregister, so teardown drop semantics are unchanged).
fn cache_lookup(ctx: usize, id: i32, kind: u8) -> Result<CachedEntry, &'static str> {
    let gen = REGISTRY_GEN.load(Ordering::Acquire);
    FN_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if cache.is_empty() {
            cache.resize_with(64, CacheSlot::default);
        }
        let idx = ((ctx >> 4) ^ (id as usize).wrapping_mul(0x9e37_79b1)) & 63;
        let slot = &mut cache[idx];
        if slot.gen == gen && slot.ctx == ctx && slot.id == id && slot.kind == kind {
            if let Some(e) = &slot.entry {
                return Ok(e.clone());
            }
        }
        let guard = registry().lock().map_err(|_| "poisoned")?;
        let found = match kind {
            0 => guard
                .fns
                .get(&id)
                .map(|(o, f)| (*o, CachedEntry::Fn(Arc::downgrade(f)))),
            1 => guard
                .fns_js
                .get(&id)
                .map(|(o, f)| (*o, CachedEntry::Js(Arc::downgrade(f)))),
            2 => guard
                .fns_engine
                .get(&id)
                .map(|(o, f)| (*o, CachedEntry::Engine(Arc::downgrade(f)))),
            _ => guard
                .fns_js_engine
                .get(&id)
                .map(|(o, f)| (*o, CachedEntry::JsEngine(Arc::downgrade(f)))),
        };
        let (owner, entry) = found.ok_or("stale")?;
        if owner != ctx {
            return Err("foreign");
        }
        slot.gen = gen;
        slot.ctx = ctx;
        slot.id = id;
        slot.kind = kind;
        slot.entry = Some(entry.clone());
        Ok(entry)
    })
}

fn lookup_fn(ctx: usize, id: i32) -> Result<HostFn, &'static str> {
    match cache_lookup(ctx, id, 0)? {
        CachedEntry::Fn(w) => w.upgrade().ok_or("stale"),
        _ => Err("stale"),
    }
}

fn lookup_fn_js(ctx: usize, id: i32) -> Result<HostFnJs, &'static str> {
    match cache_lookup(ctx, id, 1)? {
        CachedEntry::Js(w) => w.upgrade().ok_or("stale"),
        _ => Err("stale"),
    }
}

fn lookup_engine(ctx: usize, id: i32) -> Result<EngineHostFn, &'static str> {
    match cache_lookup(ctx, id, 2)? {
        CachedEntry::Engine(w) => w.upgrade().ok_or("stale"),
        _ => Err("stale"),
    }
}

fn lookup_engine_js(ctx: usize, id: i32) -> Result<EngineHostFnJs, &'static str> {
    match cache_lookup(ctx, id, 3)? {
        CachedEntry::JsEngine(w) => w.upgrade().ok_or("stale"),
        _ => Err("stale"),
    }
}

fn fail_lookup(ctx: *mut ffi::JSContext, err: &'static str) -> ffi::JSValue {
    let msg = match err {
        "foreign" => "jsrt: host function called from foreign context",
        "poisoned" => "jsrt: registry poisoned",
        _ => "jsrt: stale host function id",
    };
    let c = CString::new(msg).unwrap_or_else(|_| CString::new("host fn error").unwrap());
    unsafe { ffi::JS_ThrowInternalError(ctx, c"%s".as_ptr(), c.as_ptr()) }
}

fn throw_internal(ctx: *mut ffi::JSContext, msg: &str) -> ffi::JSValue {
    let c = CString::new(msg).unwrap_or_else(|_| CString::new("host fn error").unwrap());
    unsafe { ffi::JS_ThrowInternalError(ctx, c"%s".as_ptr(), c.as_ptr()) }
}

extern "C" {
    fn JS_NewError(ctx: *mut ffi::JSContext) -> ffi::JSValue;
}

/// KYVELIX-W500A: structured host-function error that survives the
/// host→JS boundary. A host closure returns `Err(self.to_envelope())`; the
/// trampolines (QuickJS and JSC) parse the envelope and throw a real JS
/// `Error` carrying `name`, `message`, optional `stack`, and every custom
/// property (e.g. `__kyNativeUnsupported`, `code`). Plain string errors
/// keep their historical behaviour (QuickJS `InternalError` with the
/// `host function error: ` prefix; JSC `Error` with the raw message).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct HostError {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub props: serde_json::Map<String, Json>,
}

impl HostError {
    pub fn new(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            message: message.into(),
            stack: None,
            props: serde_json::Map::new(),
        }
    }

    pub fn with_prop(mut self, key: impl Into<String>, value: Json) -> Self {
        self.props.insert(key.into(), value);
        self
    }

    pub fn with_stack(mut self, stack: impl Into<String>) -> Self {
        self.stack = Some(stack.into());
        self
    }

    /// Serialize as the wire envelope `{"__kyError":{name,message,stack?,props?}}`.
    pub fn to_envelope(&self) -> String {
        let mut inner = serde_json::Map::new();
        let name = if self.name.is_empty() { "Error" } else { self.name.as_str() };
        inner.insert("name".to_string(), Json::String(name.to_string()));
        inner.insert("message".to_string(), Json::String(self.message.clone()));
        if let Some(stack) = &self.stack {
            inner.insert("stack".to_string(), Json::String(stack.clone()));
        }
        if !self.props.is_empty() {
            inner.insert("props".to_string(), Json::Object(self.props.clone()));
        }
        let mut outer = serde_json::Map::new();
        outer.insert("__kyError".to_string(), Json::Object(inner));
        Json::Object(outer).to_string()
    }

    /// Parse a host-fn `Err(String)` as an envelope. Returns `None` for
    /// ordinary strings (including non-JSON text and JSON without
    /// `__kyError`), preserving backward compatibility.
    pub fn parse_envelope(msg: &str) -> Option<HostError> {
        let trimmed = msg.trim_start();
        if !trimmed.starts_with('{') {
            return None;
        }
        let value: Json = serde_json::from_str(trimmed).ok()?;
        let inner = value.as_object()?.get("__kyError")?;
        if let Some(text) = inner.as_str() {
            return Some(HostError::new("Error", text));
        }
        let map = inner.as_object()?;
        let name = map
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Error")
            .to_string();
        let message = map
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let stack = map.get("stack").and_then(|v| v.as_str()).map(String::from);
        let mut props = serde_json::Map::new();
        if let Some(p) = map.get("props").and_then(|v| v.as_object()) {
            for (k, v) in p {
                props.insert(k.clone(), v.clone());
            }
        }
        // Tolerate flat custom properties alongside name/message/stack.
        for (k, v) in map {
            if k == "name" || k == "message" || k == "stack" || k == "props" {
                continue;
            }
            props.insert(k.clone(), v.clone());
        }
        Some(HostError {
            name,
            message,
            stack,
            props,
        })
    }

    /// Build an envelope from an engine-agnostic `JsError` (no custom props).
    pub fn from_js_error(err: &crate::engine::JsError) -> HostError {
        match err {
            crate::engine::JsError::Exception {
                name,
                message,
                raw_stack,
                ..
            } => HostError {
                name: if name.is_empty() { "Error".to_string() } else { name.clone() },
                message: message.clone(),
                stack: if raw_stack.is_empty() { None } else { Some(raw_stack.clone()) },
                props: serde_json::Map::new(),
            },
            crate::engine::JsError::Timeout | crate::engine::JsError::Interrupted => {
                HostError::new("InternalError", "interrupted")
            }
            crate::engine::JsError::Engine(msg) => HostError::new("Error", msg.clone()),
        }
    }

    /// Build an envelope from a QuickJS `ExceptionInfo` plus captured props.
    pub fn from_exception_info(
        info: &crate::context::ExceptionInfo,
        props: serde_json::Map<String, Json>,
    ) -> HostError {
        HostError {
            name: if info.name.is_empty() { "Error".to_string() } else { info.name.clone() },
            message: info.message.clone(),
            stack: if info.raw_stack.is_empty() { None } else { Some(info.raw_stack.clone()) },
            props,
        }
    }
}

/// Throw a host-fn error: parse the structured envelope when present,
/// otherwise keep the historical `InternalError` string path.
fn throw_host_error(ctx: *mut ffi::JSContext, msg: &str) -> ffi::JSValue {
    if let Some(err) = HostError::parse_envelope(msg) {
        return throw_structured_error(ctx, &err);
    }
    throw_internal(ctx, &format!("host function error: {msg}"))
}

/// Construct a JS `Error` with `name`/`message`/`stack` and custom props,
/// then throw it (QuickJS takes ownership of the object).
fn throw_structured_error(ctx: *mut ffi::JSContext, err: &HostError) -> ffi::JSValue {
    unsafe {
        let obj = JS_NewError(ctx);
        if ffi::js_value_get_tag(obj) == ffi::JS_TAG_EXCEPTION as i32 {
            return ffi::JS_EXCEPTION;
        }
        let set_str = |key: &std::ffi::CStr, value: &str, flags: i32| -> bool {
            let v = ffi::JS_NewStringLen(ctx, value.as_ptr().cast(), value.len());
            if ffi::js_value_get_tag(v) == ffi::JS_TAG_EXCEPTION as i32 {
                return false;
            }
            let rc = ffi::JS_DefinePropertyValueStr(ctx, obj, key.as_ptr(), v, flags);
            rc >= 0
        };
        let attr = ffi::JS_PROP_WRITABLE | ffi::JS_PROP_CONFIGURABLE;
        if !set_str(c"name", &err.name, attr)
            || !set_str(c"message", &err.message, attr)
        {
            ffi::JS_FreeValue(ctx, obj);
            return ffi::JS_EXCEPTION;
        }
        if let Some(stack) = &err.stack {
            if !set_str(c"stack", stack, attr) {
                ffi::JS_FreeValue(ctx, obj);
                return ffi::JS_EXCEPTION;
            }
        }
        for (k, v) in &err.props {
            let val = json_to_js(ctx, v);
            if ffi::js_value_get_tag(val) == ffi::JS_TAG_EXCEPTION as i32 {
                ffi::JS_FreeValue(ctx, obj);
                return ffi::JS_EXCEPTION;
            }
            let atom = JS_NewAtomLen(ctx, k.as_ptr().cast(), k.len());
            if atom == 0 {
                ffi::JS_FreeValue(ctx, val);
                continue;
            }
            let rc = JS_DefinePropertyValue(ctx, obj, atom, val, ffi::JS_PROP_C_W_E);
            ffi::JS_FreeAtom(ctx, atom);
            if rc < 0 {
                ffi::JS_FreeValue(ctx, obj);
                let e = ffi::JS_GetException(ctx);
                return ffi::JS_Throw(ctx, e);
            }
        }
        ffi::JS_Throw(ctx, obj)
    }
}

/// KYVELIX-W500A: evaluate a script on behalf of a host function and, on
/// failure, return a structured [`HostError`] envelope that preserves the
/// thrown JS error's name, message, stack and custom own properties.
///
/// This is the cdp `__kyvelix_eval_script` hook: replace
/// `ctx.eval(&code, "frame-script.js").map_err(|e| e.to_string())` with
/// `eval_script_host(ctx, &code, "frame-script.js")` so a page script's
/// `__kyNativeUnsupported` flag survives the host-fn boundary.
pub fn eval_script_host(
    ctx: &mut dyn crate::engine::JsContextHandle,
    code: &str,
    filename: &str,
) -> Result<Box<dyn crate::engine::JsValueHandle>, String> {
    if let Some(q) = ctx
        .as_any()
        .downcast_ref::<crate::backends::quickjs::QuickJsContext>()
    {
        return q.eval_host_error(code, filename);
    }
    #[cfg(feature = "backend-jsc")]
    if let Some(j) = ctx
        .as_any()
        .downcast_ref::<crate::backends::jsc::JscContext>()
    {
        return j.eval_host_error(code, filename);
    }
    ctx.eval(code, filename)
        .map_err(|e| HostError::from_js_error(&e).to_envelope())
}

/// Stack-backed argument list for `&[JsValue]` host closures (≤ 8 args).
struct JsArgs {
    stack: [std::mem::MaybeUninit<JsValue>; 8],
    heap: Vec<JsValue>,
    len: usize,
    on_stack: bool,
}

impl JsArgs {
    fn new(n: usize) -> Self {
        Self {
            stack: std::array::from_fn(|_| std::mem::MaybeUninit::uninit()),
            heap: Vec::new(),
            len: 0,
            on_stack: n <= 8,
        }
    }
    fn push(&mut self, v: JsValue) {
        if self.on_stack {
            self.stack[self.len].write(v);
        } else {
            self.heap.push(v);
        }
        self.len += 1;
    }
    fn as_slice(&self) -> &[JsValue] {
        if self.on_stack {
            unsafe {
                std::slice::from_raw_parts(self.stack.as_ptr() as *const JsValue, self.len)
            }
        } else {
            &self.heap
        }
    }
}

impl Drop for JsArgs {
    fn drop(&mut self) {
        if self.on_stack {
            for i in 0..self.len {
                unsafe { self.stack[i].assume_init_drop() };
            }
        }
    }
}

/// Stack-backed argument list for `&[Box<dyn JsValueHandle>]` closures.
struct EngineArgs {
    stack: [std::mem::MaybeUninit<Box<dyn crate::engine::JsValueHandle>>; 8],
    heap: Vec<Box<dyn crate::engine::JsValueHandle>>,
    len: usize,
    on_stack: bool,
}

impl EngineArgs {
    fn new(n: usize) -> Self {
        Self {
            stack: std::array::from_fn(|_| std::mem::MaybeUninit::uninit()),
            heap: Vec::new(),
            len: 0,
            on_stack: n <= 8,
        }
    }
    fn push(&mut self, v: Box<dyn crate::engine::JsValueHandle>) {
        if self.on_stack {
            self.stack[self.len].write(v);
        } else {
            self.heap.push(v);
        }
        self.len += 1;
    }
    fn as_slice(&self) -> &[Box<dyn crate::engine::JsValueHandle>] {
        if self.on_stack {
            unsafe {
                std::slice::from_raw_parts(
                    self.stack.as_ptr() as *const Box<dyn crate::engine::JsValueHandle>,
                    self.len,
                )
            }
        } else {
            &self.heap
        }
    }
}

impl Drop for EngineArgs {
    fn drop(&mut self) {
        if self.on_stack {
            for i in 0..self.len {
                unsafe { self.stack[i].assume_init_drop() };
            }
        }
    }
}

extern "C" fn host_trampoline(
    ctx: *mut ffi::JSContext,
    this_val: ffi::JSValueConst,
    argc: std::ffi::c_int,
    argv: *mut ffi::JSValueConst,
    magic: std::ffi::c_int,
    func_data: *mut ffi::JSValueConst,
) -> ffi::JSValue {
    let t = crate::profile::start();
    let r = host_trampoline_inner(ctx, this_val, argc, argv, magic, func_data);
    crate::profile::add(&crate::profile::HOST_NS, t);
    r
}

fn host_trampoline_inner(
    ctx: *mut ffi::JSContext,
    _this_val: ffi::JSValueConst,
    argc: std::ffi::c_int,
    argv: *mut ffi::JSValueConst,
    _magic: std::ffi::c_int,
    func_data: *mut ffi::JSValueConst,
) -> ffi::JSValue {
    crate::profile::inc(&crate::profile::HOST_CALLS);
    let t_inner = crate::profile::start();
    if func_data.is_null() {
        return throw_internal(ctx, "jsrt: missing func_data");
    }
    let data = unsafe { *func_data };
    let id = unsafe { data.u.int32 };
    let f = match lookup_fn(ctx as usize, id) {
        Ok(f) => f,
        Err(e) => return fail_lookup(ctx, e),
    };
    let Some(cctx) = std::ptr::NonNull::new(ctx) else {
        return throw_internal(ctx, "jsrt: null context");
    };
    let t_args = crate::profile::start();
    let n = argc.max(0) as usize;
    let mut args = JsArgs::new(n);
    for i in 0..n {
        let v = unsafe { *argv.offset(i as isize) };
        let dup = unsafe { ffi::JS_DupValue(ctx, v) };
        args.push(JsValue::from_raw(cctx, dup));
    }
    crate::profile::add(&crate::profile::HOST_ARGS_NS, t_args);
    let mut facade = unsafe { Context::borrow_raw(ctx) };
    let result = f(&mut facade, args.as_slice());
    let out = match result {
        Ok(json) => {
            let t = crate::profile::start();
            let v = json_to_js(ctx, &json);
            crate::profile::add(&crate::profile::HOST_JSON_NS, t);
            v
        }
        Err(msg) => throw_host_error(ctx, &msg),
    };
    if let Some(t) = t_inner {
        let name = registry()
            .lock()
            .ok()
            .and_then(|g| g.names.get(&id).cloned())
            .unwrap_or_default();
        crate::profile::host_record(&name, t.elapsed().as_nanos() as u64);
    }
    out
}

/// Trampoline for [`Context::register_fn_js`]: returns an owned `JsValue`
/// to JS as-is, and on `HostJsError::Pending` returns the exception marker
/// so the pending exception (set by the closure) propagates verbatim.
extern "C" fn host_trampoline_js(
    ctx: *mut ffi::JSContext,
    this_val: ffi::JSValueConst,
    argc: std::ffi::c_int,
    argv: *mut ffi::JSValueConst,
    magic: std::ffi::c_int,
    func_data: *mut ffi::JSValueConst,
) -> ffi::JSValue {
    let t = crate::profile::start();
    let r = host_trampoline_js_inner(ctx, this_val, argc, argv, magic, func_data);
    crate::profile::add(&crate::profile::HOST_NS, t);
    r
}

fn host_trampoline_js_inner(
    ctx: *mut ffi::JSContext,
    _this_val: ffi::JSValueConst,
    argc: std::ffi::c_int,
    argv: *mut ffi::JSValueConst,
    _magic: std::ffi::c_int,
    func_data: *mut ffi::JSValueConst,
) -> ffi::JSValue {
    crate::profile::inc(&crate::profile::HOST_CALLS);
    let t_inner = crate::profile::start();
    if func_data.is_null() {
        return throw_internal(ctx, "jsrt: missing func_data");
    }
    let data = unsafe { *func_data };
    let id = unsafe { data.u.int32 };
    let f = match lookup_fn_js(ctx as usize, id) {
        Ok(f) => f,
        Err(e) => return fail_lookup(ctx, e),
    };
    let Some(cctx) = std::ptr::NonNull::new(ctx) else {
        return throw_internal(ctx, "jsrt: null context");
    };
    let n = argc.max(0) as usize;
    let mut args = JsArgs::new(n);
    for i in 0..n {
        let v = unsafe { *argv.offset(i as isize) };
        let dup = unsafe { ffi::JS_DupValue(ctx, v) };
        args.push(JsValue::from_raw(cctx, dup));
    }
    let mut facade = unsafe { Context::borrow_raw(ctx) };
    let result = f(&mut facade, args.as_slice());
    let out = match result {
        Ok(v) => {
            let raw = v.raw();
            std::mem::forget(v);
            raw
        }
        Err(HostJsError::Pending) => ffi::JS_EXCEPTION,
        Err(HostJsError::Message(msg)) => {
            throw_host_error(ctx, &msg)
        }
    };
    if let Some(t) = t_inner {
        let name = registry()
            .lock()
            .ok()
            .and_then(|g| g.names.get(&id).cloned())
            .unwrap_or_default();
        crate::profile::host_record(&name, t.elapsed().as_nanos() as u64);
    }
    out
}

/// Engine-agnostic trampoline (cdp path): builds boxed value handles
/// directly from argv (one dup per arg, no intermediate Vec<JsValue>).
extern "C" fn host_trampoline_engine(
    ctx: *mut ffi::JSContext,
    _this_val: ffi::JSValueConst,
    argc: std::ffi::c_int,
    argv: *mut ffi::JSValueConst,
    _magic: std::ffi::c_int,
    func_data: *mut ffi::JSValueConst,
) -> ffi::JSValue {
    let t = crate::profile::start();
    let r = host_trampoline_engine_inner(ctx, argc, argv, func_data);
    crate::profile::add(&crate::profile::HOST_NS, t);
    r
}

fn host_trampoline_engine_inner(
    ctx: *mut ffi::JSContext,
    argc: std::ffi::c_int,
    argv: *mut ffi::JSValueConst,
    func_data: *mut ffi::JSValueConst,
) -> ffi::JSValue {
    crate::profile::inc(&crate::profile::HOST_CALLS);
    let t_inner = crate::profile::start();
    if func_data.is_null() {
        return throw_internal(ctx, "jsrt: missing func_data");
    }
    let data = unsafe { *func_data };
    let id = unsafe { data.u.int32 };
    let f = match lookup_engine(ctx as usize, id) {
        Ok(f) => f,
        Err(e) => return fail_lookup(ctx, e),
    };
    let Some(cctx) = std::ptr::NonNull::new(ctx) else {
        return throw_internal(ctx, "jsrt: null context");
    };
    let t_args = crate::profile::start();
    let n = argc.max(0) as usize;
    let mut args = EngineArgs::new(n);
    for i in 0..n {
        let v = unsafe { *argv.offset(i as isize) };
        let dup = unsafe { ffi::JS_DupValue(ctx, v) };
        args.push(Box::new(
            crate::backends::quickjs::QuickJsValueHandle::from_raw(cctx, dup),
        ));
    }
    crate::profile::add(&crate::profile::HOST_ARGS_NS, t_args);
    let mut engine_ctx =
        std::mem::ManuallyDrop::new(unsafe { crate::backends::quickjs::QuickJsContext::borrow_raw(ctx) });
    let result = f(&mut *engine_ctx, args.as_slice());
    let out = match result {
        Ok(json) => {
            let t = crate::profile::start();
            let v = json_to_js(ctx, &json);
            crate::profile::add(&crate::profile::HOST_JSON_NS, t);
            v
        }
        Err(msg) => throw_host_error(ctx, &msg),
    };
    if let Some(t) = t_inner {
        let name = registry()
            .lock()
            .ok()
            .and_then(|g| g.names.get(&id).cloned())
            .unwrap_or_default();
        crate::profile::host_record(&name, t.elapsed().as_nanos() as u64);
    }
    out
}

/// Engine-agnostic live-JS trampoline (`register_fn_js`).
extern "C" fn host_trampoline_js_engine(
    ctx: *mut ffi::JSContext,
    _this_val: ffi::JSValueConst,
    argc: std::ffi::c_int,
    argv: *mut ffi::JSValueConst,
    _magic: std::ffi::c_int,
    func_data: *mut ffi::JSValueConst,
) -> ffi::JSValue {
    let t = crate::profile::start();
    let r = host_trampoline_js_engine_inner(ctx, argc, argv, func_data);
    crate::profile::add(&crate::profile::HOST_NS, t);
    r
}

fn host_trampoline_js_engine_inner(
    ctx: *mut ffi::JSContext,
    argc: std::ffi::c_int,
    argv: *mut ffi::JSValueConst,
    func_data: *mut ffi::JSValueConst,
) -> ffi::JSValue {
    crate::profile::inc(&crate::profile::HOST_CALLS);
    let t_inner = crate::profile::start();
    if func_data.is_null() {
        return throw_internal(ctx, "jsrt: missing func_data");
    }
    let data = unsafe { *func_data };
    let id = unsafe { data.u.int32 };
    let f = match lookup_engine_js(ctx as usize, id) {
        Ok(f) => f,
        Err(e) => return fail_lookup(ctx, e),
    };
    let Some(cctx) = std::ptr::NonNull::new(ctx) else {
        return throw_internal(ctx, "jsrt: null context");
    };
    let n = argc.max(0) as usize;
    let mut args = EngineArgs::new(n);
    for i in 0..n {
        let v = unsafe { *argv.offset(i as isize) };
        let dup = unsafe { ffi::JS_DupValue(ctx, v) };
        args.push(Box::new(
            crate::backends::quickjs::QuickJsValueHandle::from_raw(cctx, dup),
        ));
    }
    let mut engine_ctx =
        std::mem::ManuallyDrop::new(unsafe { crate::backends::quickjs::QuickJsContext::borrow_raw(ctx) });
    let result = f(&mut *engine_ctx, args.as_slice());
    let out = match result {
        Ok(handle) => {
            let native = handle
                .as_any()
                .downcast_ref::<crate::backends::quickjs::QuickJsValueHandle>()
                .map(|h| h.inner_clone());
            match native {
                Some(v) => {
                    let raw = v.raw();
                    std::mem::forget(v);
                    raw
                }
                None => throw_internal(
                    ctx,
                    "register_fn_js: returned value is not from the QuickJS backend",
                ),
            }
        }
        Err(msg) => throw_host_error(ctx, &msg),
    };
    if let Some(t) = t_inner {
        let name = registry()
            .lock()
            .ok()
            .and_then(|g| g.names.get(&id).cloned())
            .unwrap_or_default();
        crate::profile::host_record(&name, t.elapsed().as_nanos() as u64);
    }
    out
}

// KYVELIX-W452A: atom-based property definition for JSON object keys.
// `JS_DefinePropertyValueStr` allocates a CString + strlen per key; the
// length-aware atom path avoids both on large host-fn replies (DOM payloads).
extern "C" {
    fn JS_NewAtomLen(ctx: *mut ffi::JSContext, str: *const std::os::raw::c_char, len: usize) -> u32;
    fn JS_DefinePropertyValue(
        ctx: *mut ffi::JSContext,
        this_obj: ffi::JSValue,
        prop: u32,
        val: ffi::JSValue,
        flags: i32,
    ) -> i32;
    /// KYVELIX-WKA25: QuickJS's own JSON parser (declared here like the two
    /// bindings above — the vendored `quickjs-ng` Rust crate does not bind
    /// it). Used for wide compound host-fn replies.
    fn JS_ParseJSON(
        ctx: *mut ffi::JSContext,
        buf: *const std::os::raw::c_char,
        buf_len: usize,
        filename: *const std::os::raw::c_char,
    ) -> ffi::JSValue;
}

/// KYVELIX-WKA25: build a wide compound reply with ONE native JSON parse
/// instead of N atom-interning property definitions.
///
/// A DOM host fn's reply is a JSON tree (`[slot, gen, …]` handle lists, an
/// attribute map, a computed-style object). Building it element by element
/// costs one atom intern + one shape transition per property; QuickJS's own
/// parser does the same work with a tight loop and no per-key atom lookups.
/// Measured on the QuickJS backend: host-reply marshalling was 1.45 s of
/// 4.0 s of host-call wall time on react.dev (93 k calls).
///
/// `None` means "not worth it / not usable": the caller keeps the direct
/// builder (which is faster for small values and for flat scalar arrays,
/// where `JS_NewArray` + N index defines is already one pass).
fn json_via_native_parse(ctx: *mut ffi::JSContext, v: &Json) -> Option<ffi::JSValue> {
    // Below this property/element count the direct builder wins (it avoids
    // the serialise + parse pair entirely).
    const WIDE: usize = 8;
    // KYVELIX-WKA25: one env kill switch for the whole native-parse fast
    // path (`0` = always use the direct builder). Also the A/B control for
    // measuring the change on a single artifact.
    if !crate::host_json_native() {
        return None;
    }
    let wide = match v {
        Json::Object(m) => m.len() >= WIDE,
        // A flat scalar array (`[s, g, s, g, …]`) is the hot DOM shape; the
        // direct path is one C call per element with no text, so only much
        // wider arrays take the parser.
        Json::Array(a) => a.len() >= WIDE * 4,
        _ => false,
    };
    if !wide {
        return None;
    }
    let text = serde_json::to_string(v).ok()?;
    // NUL-terminated file name for the parser's error messages (static).
    const FILENAME: &[u8] = b"kyvelix-host-reply\0";
    let parsed = unsafe {
        JS_ParseJSON(
            ctx,
            text.as_ptr().cast(),
            text.len(),
            FILENAME.as_ptr().cast(),
        )
    };
    if ffi::js_value_get_tag(parsed) == ffi::JS_TAG_EXCEPTION as i32 {
        // Free the pending exception and fall back to the direct builder.
        unsafe {
            let e = ffi::JS_GetException(ctx);
            ffi::JS_FreeValue(ctx, e);
        }
        return None;
    }
    Some(parsed)
}

pub(crate) fn json_to_js(ctx: *mut ffi::JSContext, v: &Json) -> ffi::JSValue {
    if let Some(parsed) = json_via_native_parse(ctx, v) {
        return parsed;
    }
    match v {
        Json::Null => ffi::JS_NULL,
        Json::Bool(b) => ffi::js_mkval(ffi::JS_TAG_BOOL, i32::from(*b)),
        Json::Number(n) => {
            if let Some(i) = n.as_i64() {
                if let Ok(i32v) = i32::try_from(i) {
                    return ffi::js_mkval(ffi::JS_TAG_INT, i32v);
                }
                ffi::js_new_float64(i as f64)
            } else {
                let d = n.as_f64().unwrap_or(f64::NAN);
                // Normalize integral doubles to JS int32 so callers observe
                // JS_TAG_INT (matches QuickJS number canonicalization).
                if d.fract() == 0.0 && d >= f64::from(i32::MIN) && d <= f64::from(i32::MAX) {
                    return ffi::js_mkval(ffi::JS_TAG_INT, d as i32);
                }
                ffi::js_new_float64(d)
            }
        }
        Json::String(s) => unsafe {
            ffi::JS_NewStringLen(ctx, s.as_ptr().cast(), s.len())
        },
        Json::Array(items) => {
            let arr = unsafe { ffi::JS_NewArray(ctx) };
            if ffi::js_value_get_tag(arr) == ffi::JS_TAG_EXCEPTION as i32 {
                return arr;
            }
            for (i, item) in items.iter().enumerate() {
                let elem = json_to_js(ctx, item);
                // Define own data properties (JSON.parse semantics): a
                // prototype setter on Array.prototype must not intercept.
                let rc = unsafe {
                    ffi::JS_DefinePropertyValueUint32(ctx, arr, i as u32, elem, ffi::JS_PROP_C_W_E)
                };
                if rc < 0 {
                    unsafe {
                        ffi::JS_FreeValue(ctx, arr);
                        let e = ffi::JS_GetException(ctx);
                        return ffi::JS_Throw(ctx, e);
                    }
                }
            }
            arr
        }
        Json::Object(map) => {
            let obj = unsafe { ffi::JS_NewObject(ctx) };
            if ffi::js_value_get_tag(obj) == ffi::JS_TAG_EXCEPTION as i32 {
                return obj;
            }
            for (k, item) in map {
                let val = json_to_js(ctx, item);
                let atom = unsafe {
                    JS_NewAtomLen(ctx, k.as_ptr().cast(), k.len())
                };
                if atom == 0 {
                    // JS_ATOM_NULL: key could not be interned; drop the value.
                    unsafe { ffi::JS_FreeValue(ctx, val) };
                    continue;
                }
                let rc = unsafe {
                    JS_DefinePropertyValue(ctx, obj, atom, val, ffi::JS_PROP_C_W_E)
                };
                unsafe { ffi::JS_FreeAtom(ctx, atom) };
                if rc < 0 {
                    unsafe {
                        ffi::JS_FreeValue(ctx, obj);
                        let e = ffi::JS_GetException(ctx);
                        return ffi::JS_Throw(ctx, e);
                    }
                }
            }
            obj
        }
    }
}

/// Convert a MessagePort to a JS object with postMessage/close/onmessage.
/// This creates a minimal MessagePort-like object for SharedWorker communication.
pub(crate) fn message_port_to_js(ctx: *mut ffi::JSContext, port: crate::workers::MessagePort) -> ffi::JSValue {
    let obj = unsafe { ffi::JS_NewObject(ctx) };
    if ffi::js_value_get_tag(obj) == ffi::JS_TAG_EXCEPTION as i32 {
        return obj;
    }
    // Store the port in a way that the host function can retrieve it
    // We'll use a global registry for MessagePorts
    let port_id = crate::workers::register_message_port(port);
    let id_val = ffi::js_mkval(ffi::JS_TAG_INT, port_id as i32);
    let cname = unsafe { std::ffi::CString::new("__kyvelix_port_id").unwrap() };
    unsafe {
        ffi::JS_DefinePropertyValueStr(ctx, obj, cname.as_ptr(), id_val, ffi::JS_PROP_C_W_E);
    }
    // postMessage method
    let post_msg_fn = unsafe {
        ffi::JS_NewCFunctionData(ctx, crate::workers::message_port_post_message_trampoline, 1, 0, 1, &mut ffi::js_mkval(ffi::JS_TAG_INT, 0))
    };
    let cname = unsafe { std::ffi::CString::new("postMessage").unwrap() };
    unsafe {
        ffi::JS_DefinePropertyValueStr(ctx, obj, cname.as_ptr(), post_msg_fn, ffi::JS_PROP_C_W_E);
    }
    // close method
    let close_fn = unsafe {
        ffi::JS_NewCFunctionData(ctx, crate::workers::message_port_close_trampoline, 0, 0, 1, &mut ffi::js_mkval(ffi::JS_TAG_INT, 0))
    };
    let cname = unsafe { std::ffi::CString::new("close").unwrap() };
    unsafe {
        ffi::JS_DefinePropertyValueStr(ctx, obj, cname.as_ptr(), close_fn, ffi::JS_PROP_C_W_E);
    }
    // onmessage property (settable)
    let cname = unsafe { std::ffi::CString::new("onmessage").unwrap() };
    unsafe {
        ffi::JS_DefinePropertyValueStr(ctx, obj, cname.as_ptr(), ffi::JS_UNDEFINED, ffi::JS_PROP_C_W_E);
    }
    obj
}

impl Context {
    /// Register a Rust closure as a global JS function.
    ///
    /// `length` is the declared JS arity. Errors from the closure surface as
    /// `InternalError` thrown in JS.
    pub fn register_fn<F>(&mut self, name: &str, length: i32, f: F) -> Result<(), String>
    where
        F: Fn(&mut Context, &[JsValue]) -> Result<Json, String> + Send + Sync + 'static,
    {
        crate::profile::inc(&crate::profile::REGISTER_CALLS);
        let t = crate::profile::start();
        let r = self.register_fn_inner(name, length, f);
        crate::profile::add(&crate::profile::REGISTER_NS, t);
        r
    }

    fn register_fn_inner<F>(&mut self, name: &str, length: i32, f: F) -> Result<(), String>
    where
        F: Fn(&mut Context, &[JsValue]) -> Result<Json, String> + Send + Sync + 'static,
    {
        // KYVELIX-W140A: registering a host fn mutates the context (global
        // object, registry) — enter the thread-affinity guard. The
        // violation rides the existing `String` error channel. The guard is
        // bound so it covers the whole registration, not just the entry.
        let _affinity = match self.enter_affinity() {
            Ok(guard) => guard,
            Err(v) => return Err(v.to_string()),
        };
        let id = {
            let mut g = registry().lock().map_err(|_| "registry poisoned")?;
            let id = g.next_id;
            g.next_id = g.next_id.checked_add(1).ok_or("host fn id overflow")?;
            g.fns.insert(id, (self.raw() as usize, Arc::new(f) as HostFn));
            // KYVELIX-W625A: the diagnostic name map is only read by the
            // opt-in profiler (`host_record`), which is gated by
            // `profile::enabled()`. Skip the per-registration `String`
            // allocation when profiling is off — a page registers ~186 host
            // fns per realm, one realm per `<iframe>`, so this is ~186×N
            // pointless allocations per page.
            if crate::profile::enabled() {
                g.names.insert(id, name.to_string());
            }
            // KYVELIX-W634A: no `REGISTRY_GEN` bump here. Ids are allocated
            // monotonically and never reused, so a freshly registered id can
            // never have a stale thread-local cache entry; only
            // `unregister_host_fns` (which can retire a live id) needs the
            // invalidation. This drops one atomic RMW on a process-shared
            // cache line per host fn — ~186 per realm, one realm per iframe.
            id
        };
        let mut data = ffi::js_mkval(ffi::JS_TAG_INT, id);
        let cname = intern_host_fn_cstring(name)?;
        let func = unsafe {
            ffi::JS_NewCFunctionData(self.raw(), host_trampoline, length, 0, 1, &mut data)
        };
        if ffi::js_value_get_tag(func) == ffi::JS_TAG_EXCEPTION as i32 {
            unsafe {
                let e = ffi::JS_GetException(self.raw());
                ffi::JS_FreeValue(self.raw(), e);
            }
            return Err("JS_NewCFunctionData failed".into());
        }
        let global = self.global();
        // KYVELIX-W82B-FIX: host fns must be NON-ENUMERABLE on globalThis —
        // Chrome keeps its internals off Object.keys(window); JS_SetPropertyStr
        // made them enumerable own props (105 leaked __kyvelix_* names).
        let rc = unsafe {
            ffi::JS_DefinePropertyValueStr(
                self.raw(),
                global.raw(),
                cname.as_ptr(),
                func,
                ffi::JS_PROP_CONFIGURABLE | ffi::JS_PROP_WRITABLE,
            )
        };
        if rc < 0 {
            unsafe {
                let e = ffi::JS_GetException(self.raw());
                ffi::JS_FreeValue(self.raw(), e);
            }
            return Err("failed to install global function".into());
        }
        Ok(())
    }

    /// Register a Rust closure as a global JS function with live-JS
    /// semantics: the closure returns an owned `JsValue` (handed to JS
    /// as-is) and can propagate a pending JS exception verbatim via
    /// [`HostJsError::Pending`] — unlike [`Context::register_fn`], which
    /// only supports JSON values and `InternalError` strings.
    ///
    /// `length` is the declared JS arity.
    pub fn register_fn_js<F>(&mut self, name: &str, length: i32, f: F) -> Result<(), String>
    where
        F: Fn(&mut Context, &[JsValue]) -> Result<JsValue, HostJsError> + Send + Sync + 'static,
    {
        // KYVELIX-W140A: see `register_fn` — same guard, same channel. Bound so
        // the guard covers the whole registration.
        let _affinity = match self.enter_affinity() {
            Ok(guard) => guard,
            Err(v) => return Err(v.to_string()),
        };
        let id = {
            let mut g = registry().lock().map_err(|_| "registry poisoned")?;
            let id = g.next_id;
            g.next_id = g.next_id.checked_add(1).ok_or("host fn id overflow")?;
            g.fns_js.insert(id, (self.raw() as usize, Arc::new(f) as HostFnJs));
            // KYVELIX-W625A: the diagnostic name map is only read by the
            // opt-in profiler (`host_record`), which is gated by
            // `profile::enabled()`. Skip the per-registration `String`
            // allocation when profiling is off — a page registers ~186 host
            // fns per realm, one realm per `<iframe>`, so this is ~186×N
            // pointless allocations per page.
            if crate::profile::enabled() {
                g.names.insert(id, name.to_string());
            }
            // KYVELIX-W634A: ids are never reused, so no `REGISTRY_GEN` bump
            // is needed on registration (see `register_fn_inner`).
            id
        };
        let mut data = ffi::js_mkval(ffi::JS_TAG_INT, id);
        let cname = intern_host_fn_cstring(name)?;
        let func = unsafe {
            ffi::JS_NewCFunctionData(self.raw(), host_trampoline_js, length, 0, 1, &mut data)
        };
        if ffi::js_value_get_tag(func) == ffi::JS_TAG_EXCEPTION as i32 {
            unsafe {
                let e = ffi::JS_GetException(self.raw());
                ffi::JS_FreeValue(self.raw(), e);
            }
            return Err("JS_NewCFunctionData failed".into());
        }
        let global = self.global();
        // KYVELIX-W82B-FIX: host fns must be NON-ENUMERABLE on globalThis —
        // Chrome keeps its internals off Object.keys(window); JS_SetPropertyStr
        // made them enumerable own props (105 leaked __kyvelix_* names).
        let rc = unsafe {
            ffi::JS_DefinePropertyValueStr(
                self.raw(),
                global.raw(),
                cname.as_ptr(),
                func,
                ffi::JS_PROP_CONFIGURABLE | ffi::JS_PROP_WRITABLE,
            )
        };
        if rc < 0 {
            unsafe {
                let e = ffi::JS_GetException(self.raw());
                ffi::JS_FreeValue(self.raw(), e);
            }
            return Err("failed to install global function".into());
        }
        Ok(())
    }

    /// KYVELIX-W470A: register an engine-agnostic host closure (the cdp
    /// path) with a dedicated trampoline that builds boxed value handles
    /// directly from argv (one dup per arg, no intermediate Vec<JsValue>).
    pub(crate) fn register_fn_engine(
        &mut self,
        name: &str,
        length: i32,
        f: EngineHostFn,
    ) -> Result<(), String> {
        crate::profile::inc(&crate::profile::REGISTER_CALLS);
        let t = crate::profile::start();
        let r = self.register_fn_engine_inner(name, length, f);
        crate::profile::add(&crate::profile::REGISTER_NS, t);
        r
    }

    fn register_fn_engine_inner(
        &mut self,
        name: &str,
        length: i32,
        f: EngineHostFn,
    ) -> Result<(), String> {
        let _affinity = match self.enter_affinity() {
            Ok(guard) => guard,
            Err(v) => return Err(v.to_string()),
        };
        let id = {
            let mut g = registry().lock().map_err(|_| "registry poisoned")?;
            let id = g.next_id;
            g.next_id = g.next_id.checked_add(1).ok_or("host fn id overflow")?;
            g.fns_engine.insert(id, (self.raw() as usize, f));
            // KYVELIX-W625A: the diagnostic name map is only read by the
            // opt-in profiler (`host_record`), which is gated by
            // `profile::enabled()`. Skip the per-registration `String`
            // allocation when profiling is off — a page registers ~186 host
            // fns per realm, one realm per `<iframe>`, so this is ~186×N
            // pointless allocations per page.
            if crate::profile::enabled() {
                g.names.insert(id, name.to_string());
            }
            // KYVELIX-W634A: ids are never reused, so no `REGISTRY_GEN` bump
            // is needed on registration (see `register_fn_inner`).
            id
        };
        let mut data = ffi::js_mkval(ffi::JS_TAG_INT, id);
        let cname = intern_host_fn_cstring(name)?;
        let func = unsafe {
            ffi::JS_NewCFunctionData(self.raw(), host_trampoline_engine, length, 0, 1, &mut data)
        };
        if ffi::js_value_get_tag(func) == ffi::JS_TAG_EXCEPTION as i32 {
            unsafe {
                let e = ffi::JS_GetException(self.raw());
                ffi::JS_FreeValue(self.raw(), e);
            }
            return Err("JS_NewCFunctionData failed".into());
        }
        let global = self.global();
        let rc = unsafe {
            ffi::JS_DefinePropertyValueStr(
                self.raw(),
                global.raw(),
                cname.as_ptr(),
                func,
                ffi::JS_PROP_CONFIGURABLE | ffi::JS_PROP_WRITABLE,
            )
        };
        if rc < 0 {
            unsafe {
                let e = ffi::JS_GetException(self.raw());
                ffi::JS_FreeValue(self.raw(), e);
            }
            return Err("failed to install global function".into());
        }
        Ok(())
    }

    /// KYVELIX-W470A: engine-agnostic live-JS host closure (`register_fn_js`).
    pub(crate) fn register_fn_js_engine(
        &mut self,
        name: &str,
        length: i32,
        f: EngineHostFnJs,
    ) -> Result<(), String> {
        crate::profile::inc(&crate::profile::REGISTER_CALLS);
        let t = crate::profile::start();
        let r = self.register_fn_js_engine_inner(name, length, f);
        crate::profile::add(&crate::profile::REGISTER_NS, t);
        r
    }

    fn register_fn_js_engine_inner(
        &mut self,
        name: &str,
        length: i32,
        f: EngineHostFnJs,
    ) -> Result<(), String> {
        let _affinity = match self.enter_affinity() {
            Ok(guard) => guard,
            Err(v) => return Err(v.to_string()),
        };
        let id = {
            let mut g = registry().lock().map_err(|_| "registry poisoned")?;
            let id = g.next_id;
            g.next_id = g.next_id.checked_add(1).ok_or("host fn id overflow")?;
            g.fns_js_engine.insert(id, (self.raw() as usize, f));
            // KYVELIX-W625A: the diagnostic name map is only read by the
            // opt-in profiler (`host_record`), which is gated by
            // `profile::enabled()`. Skip the per-registration `String`
            // allocation when profiling is off — a page registers ~186 host
            // fns per realm, one realm per `<iframe>`, so this is ~186×N
            // pointless allocations per page.
            if crate::profile::enabled() {
                g.names.insert(id, name.to_string());
            }
            // KYVELIX-W634A: ids are never reused, so no `REGISTRY_GEN` bump
            // is needed on registration (see `register_fn_inner`).
            id
        };
        let mut data = ffi::js_mkval(ffi::JS_TAG_INT, id);
        let cname = intern_host_fn_cstring(name)?;
        let func = unsafe {
            ffi::JS_NewCFunctionData(self.raw(), host_trampoline_js_engine, length, 0, 1, &mut data)
        };
        if ffi::js_value_get_tag(func) == ffi::JS_TAG_EXCEPTION as i32 {
            unsafe {
                let e = ffi::JS_GetException(self.raw());
                ffi::JS_FreeValue(self.raw(), e);
            }
            return Err("JS_NewCFunctionData failed".into());
        }
        let global = self.global();
        let rc = unsafe {
            ffi::JS_DefinePropertyValueStr(
                self.raw(),
                global.raw(),
                cname.as_ptr(),
                func,
                ffi::JS_PROP_CONFIGURABLE | ffi::JS_PROP_WRITABLE,
            )
        };
        if rc < 0 {
            unsafe {
                let e = ffi::JS_GetException(self.raw());
                ffi::JS_FreeValue(self.raw(), e);
            }
            return Err("failed to install global function".into());
        }
        Ok(())
    }

    /// Unregister all host functions bound to this context.
    ///
    /// Teardown order is load-bearing: the removed closures are collected
    /// into a `Vec` while the registry lock is held and dropped only AFTER
    /// the lock is released. A closure can hold the last `Arc<Mutex<Context>>`
    /// of *another* context, so dropping it in place runs that context's
    /// `Drop` → `unregister_host_fns` → `registry().lock()`. The
    /// `OnceLock<Mutex<..>>` is not reentrant, so an in-place drop while the
    /// lock is held self-deadlocks (observed as a permanent hang at context
    /// teardown whenever two contexts reference each other through host fns).
    pub(crate) fn unregister_host_fns(&self) {
        let me = self.raw() as usize;
        // Clone the closures out under the lock (a cheap Arc refcount bump)
        // so the map entries are removed WITHOUT dropping them in place.
        let (fns, fns_js, fns_engine, fns_js_engine): (
            Vec<HostFn>,
            Vec<HostFnJs>,
            Vec<EngineHostFn>,
            Vec<EngineHostFnJs>,
        ) = {
            let Ok(mut g) = registry().lock() else {
                return;
            };
            let mut fns: Vec<HostFn> = Vec::new();
            let mut fns_js: Vec<HostFnJs> = Vec::new();
            let mut fns_engine: Vec<EngineHostFn> = Vec::new();
            let mut fns_js_engine: Vec<EngineHostFnJs> = Vec::new();
            let mut removed_ids: Vec<i32> = Vec::new();
            g.fns.retain(|id, (owner, f)| {
                if *owner == me {
                    fns.push(f.clone());
                    removed_ids.push(*id);
                    false
                } else {
                    true
                }
            });
            g.fns_js.retain(|id, (owner, f)| {
                if *owner == me {
                    fns_js.push(f.clone());
                    removed_ids.push(*id);
                    false
                } else {
                    true
                }
            });
            g.fns_engine.retain(|id, (owner, f)| {
                if *owner == me {
                    fns_engine.push(f.clone());
                    removed_ids.push(*id);
                    false
                } else {
                    true
                }
            });
            g.fns_js_engine.retain(|id, (owner, f)| {
                if *owner == me {
                    fns_js_engine.push(f.clone());
                    removed_ids.push(*id);
                    false
                } else {
                    true
                }
            });
            for id in removed_ids {
                g.names.remove(&id);
            }
            REGISTRY_GEN.fetch_add(1, Ordering::Release);
            (fns, fns_js, fns_engine, fns_js_engine)
        };
        // Lock released: dropping these may run other contexts' `Drop`
        // (which re-locks the registry). Safe now.
        drop(fns);
        drop(fns_js);
        drop(fns_engine);
        drop(fns_js_engine);
    }
}
