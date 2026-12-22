//! KYVELIX-W87B — real WebAssembly execution for the QuickJS backend.
//!
//! QuickJS-NG ships no WASM engine, so the `WebAssembly.*` surface is served
//! by wasmtime through the host-fn seam: [`WasmHost`] owns the wasmtime
//! engine plus a module/instance table, and [`WasmHost::install_host_fns`]
//! exposes it to JS as non-enumerable `__kyvWasm*` globals (the prelude's
//! `WebAssembly` object forwards to them when they exist).
//!
//! Everything lives behind the `wasm-wasmtime` cargo feature — the default
//! QuickJS build neither compiles nor links wasmtime (zero-cost when off).
//! Only engine-agnostic seam types (`JsContextHandle`/`JsValueHandle`) cross
//! out of this module, per readme.md §5.0.
//!
//! # KYVELIX-W93A — JS functions as wasm imports
//!
//! A wasm module's imports arrive at this bridge as JSON, and a JS function
//! cannot cross as JSON. So the prelude registers each callback with
//! `__kyvWasmRegFn(fn)` (returns an id) and passes it in the import spec as
//! `{"kind":"func","jsId":N,"params":[..],"results":[..]}`. Each context
//! owns a [`JsFnTable`] of those callbacks; the wasmtime host closure
//! recovers it from the store payload and calls back into the owning
//! context (see [`JsFnTable::call_fn`]).
//!
//! Re-entrancy rules (wasm → JS → wasm):
//!
//! * It is a **stack discipline**: QuickJS is single-threaded per context
//!   and every crossing runs on that context's thread, so the native stack
//!   grows monotonically. [`MAX_WASM_JS_DEPTH`] bounds it.
//! * `__kyvWasmCall`/`__kyvWasmInstantiate` never hold the process-wide
//!   state lock while wasm executes, so a callback may instantiate and call
//!   *other* instances. Re-entering the *same* instance would alias
//!   `&mut Store`, which wasmtime forbids — that is refused with a clear
//!   error instead of deadlocking (see [`WasmHost::call`]).
//! * A callback runs with the owning context alive. If that context is
//!   torn down while an instance survives, [`context_dropped`] retires the
//!   table and later import calls trap instead of touching freed memory.

use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use serde_json::{json, Value as Json};
use wasmtime::{
    Engine, Extern, ExternType, Func, FuncType, Global, GlobalType, Instance, Linker, Memory,
    MemoryType, Module, Mutability, Store, Val, ValType,
};

use crate::backends::quickjs::QuickJsValueHandle;
use crate::engine::{JsContextHandle, JsValueHandle};
use crate::ffi;
use crate::function::json_to_js;
use crate::value::JsValue;

/// WASM value — the subset of `wasmtime::Val` the JS bridge supports.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WasmVal {
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
}

impl WasmVal {
    fn to_val(self) -> Val {
        match self {
            WasmVal::I32(v) => Val::I32(v),
            WasmVal::I64(v) => Val::I64(v),
            WasmVal::F32(v) => Val::F32(v.to_bits()),
            WasmVal::F64(v) => Val::F64(v.to_bits()),
        }
    }

    fn from_val(v: &Val) -> Option<WasmVal> {
        match v {
            Val::I32(v) => Some(WasmVal::I32(*v)),
            Val::I64(v) => Some(WasmVal::I64(*v)),
            Val::F32(b) => Some(WasmVal::F32(f32::from_bits(*b))),
            Val::F64(b) => Some(WasmVal::F64(f64::from_bits(*b))),
            _ => None,
        }
    }

    /// JSON form: bare number for i32/i64/f64, `{"type":"f32","value":n}` for
    /// f32 (JSON has no f32 distinction).
    pub fn to_json(&self) -> Json {
        match self {
            WasmVal::I32(v) => json!(v),
            WasmVal::I64(v) => json!(v),
            WasmVal::F32(v) => json!({ "type": "f32", "value": v }),
            WasmVal::F64(v) => json!(v),
        }
    }

    /// Accepts `{"type":"i32|i64|f32|f64","value":n}` or a bare JSON number
    /// (integral and i32-fitting → i32, else f64).
    fn from_json(v: &Json) -> Result<WasmVal, String> {
        if let Some(obj) = v.as_object() {
            let ty = obj.get("type").and_then(|t| t.as_str()).unwrap_or("");
            let val = obj.get("value").ok_or("wasm arg object missing 'value'")?;
            match ty {
                "i32" => Ok(WasmVal::I32(
                    val.as_i64().ok_or("i32 arg not a number")? as i32,
                )),
                "i64" => Ok(WasmVal::I64(val.as_i64().ok_or("i64 arg not a number")?)),
                "f32" => Ok(WasmVal::F32(
                    val.as_f64().ok_or("f32 arg not a number")? as f32,
                )),
                "f64" => Ok(WasmVal::F64(val.as_f64().ok_or("f64 arg not a number")?)),
                other => Err(format!("unsupported wasm value type '{other}'")),
            }
        } else if let Some(n) = v.as_number() {
            if let Some(i) = n.as_i64() {
                if let Ok(i32v) = i32::try_from(i) {
                    Ok(WasmVal::I32(i32v))
                } else {
                    Ok(WasmVal::I64(i))
                }
            } else {
                Ok(WasmVal::F64(n.as_f64().ok_or("unrepresentable number")?))
            }
        } else {
            Err("wasm arg must be a number or {type,value} object".into())
        }
    }
}

fn ty_from_str(s: &str) -> Result<ValType, String> {
    match s {
        "i32" => Ok(ValType::I32),
        "i64" => Ok(ValType::I64),
        "f32" => Ok(ValType::F32),
        "f64" => Ok(ValType::F64),
        other => Err(format!("unsupported wasm value type '{other}'")),
    }
}

fn kind_name(ty: &ExternType) -> &'static str {
    match ty {
        ExternType::Func(_) => "func",
        ExternType::Global(_) => "global",
        ExternType::Memory(_) => "memory",
        ExternType::Table(_) => "table",
        ExternType::Tag(_) => "tag",
    }
}

/// Maximum wasm↔JS re-entrancy depth (wasm → JS → wasm → …).
///
/// Every crossing costs a QuickJS frame plus a wasmtime frame on the same
/// native stack, so an unbounded chain would smash the process stack long
/// before any JS or wasm limit fires. Trapping at 64 (≈32 crossings) keeps
/// the bridge a stack discipline.
pub const MAX_WASM_JS_DEPTH: usize = 64;

/// Per-context table of JS functions that wasm modules may import.
///
/// Created by [`WasmHost::install_host_fns`] for one context and published
/// in the process-wide [`TABLES`] registry (keyed by the native context
/// pointer) so `Context::drop` can retire it. Retiring clears the stored
/// functions *while the context is still alive* — freeing a `JsValue`
/// after `JS_FreeContext` is UB — and flips [`Self::alive`] to false, so a
/// later import call through a surviving instance traps with a clear
/// message instead of dereferencing freed memory.
struct JsFnTable {
    /// Owning QuickJS context. Only dereferenced while `alive` is true.
    ctx: *mut ffi::JSContext,
    alive: AtomicBool,
    fns: Mutex<HashMap<u64, JsValue>>,
    next_id: AtomicU64,
    /// Current wasm↔JS nesting depth on this context.
    depth: AtomicUsize,
}

// SAFETY: the table holds a raw QuickJS pointer plus JS values tied to one
// context. QuickJS contexts are single-threaded, every access is serialized
// by the CDP dispatcher, and retirement happens on that same thread before
// `JS_FreeContext` — so sharing the table inside an `Arc` across threads is
// sound (same argument as `Context`'s own `unsafe impl Send`).
unsafe impl Send for JsFnTable {}
unsafe impl Sync for JsFnTable {}

impl JsFnTable {
    fn new(ctx: *mut ffi::JSContext) -> Self {
        Self {
            ctx,
            alive: AtomicBool::new(true),
            fns: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            depth: AtomicUsize::new(0),
        }
    }

    /// A table with no owning context: `jsId` imports trap with "owning JS
    /// context is gone". Used by the standalone [`WasmHost::instantiate`]
    /// entry point (no JS realm attached).
    fn detached() -> Self {
        let t = Self::new(std::ptr::null_mut());
        t.alive.store(false, Ordering::Relaxed);
        t
    }

    /// Register a JS function, returning its id. The function is
    /// reference-counted into the table, so it stays callable even after
    /// the caller drops its own reference.
    fn register(&self, func: JsValue) -> Result<u64, String> {
        if !self.alive.load(Ordering::Relaxed) {
            return Err("wasm import: owning JS context is gone".into());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut g = self.fns.lock().map_err(|_| "wasm js-fn table poisoned")?;
        g.insert(id, func);
        Ok(id)
    }

    /// Call a registered JS function with JSON args, returning its JSON
    /// results. Re-enters the owning context (the caller already runs on
    /// that context's thread — QuickJS is single-threaded per context).
    fn call_fn(&self, id: u64, args: &[Json]) -> Result<Vec<Json>, String> {
        if !self.alive.load(Ordering::Relaxed) {
            return Err("wasm import: owning JS context is gone".into());
        }
        let ctx = self.ctx;
        let Some(cctx) = NonNull::new(ctx) else {
            return Err("wasm import: null JS context".into());
        };
        // Clone (reference-count) the function out so the table lock is not
        // held across the call — the callback may register more functions.
        let func = {
            let g = self.fns.lock().map_err(|_| "wasm js-fn table poisoned")?;
            g.get(&id)
                .cloned()
                .ok_or_else(|| format!("wasm import: unknown JS function id {id}"))?
        };
        // Marshal args to JS values. `json_to_js` returns owned values for
        // heap types and borrowed primitives for the rest; wrapping each in
        // a `JsValue` makes the free uniform (`JS_FreeValue` is a no-op on
        // primitives).
        let mut argv: Vec<JsValue> = Vec::with_capacity(args.len());
        for a in args {
            argv.push(JsValue::from_raw(cctx, json_to_js(ctx, a)));
        }
        let mut argv_raw: Vec<ffi::JSValue> = argv.iter().map(JsValue::raw).collect();
        // SAFETY: `ctx` is alive (checked above), `func` is a live function
        // object owned by this table, and `argv_raw` outlives the call.
        let ret = unsafe {
            ffi::JS_Call(
                ctx,
                func.raw(),
                ffi::JS_UNDEFINED,
                argv_raw.len() as std::ffi::c_int,
                argv_raw.as_mut_ptr(),
            )
        };
        if ffi::js_value_get_tag(ret) == ffi::JS_TAG_EXCEPTION as i32 {
            // Drain the pending exception so the context stays usable.
            let exc = unsafe { ffi::JS_GetException(ctx) };
            let v = JsValue::from_raw(cctx, exc);
            return Err(format!(
                "wasm import JS callback threw: {}",
                v.to_display_string()
            ));
        }
        let out = JsValue::from_raw(cctx, ret);
        // An Array return is the positional result list; anything else is a
        // single result (only valid when the import declares one result).
        Ok(match out.to_json() {
            Json::Array(items) => items,
            other => vec![other],
        })
    }

    /// Enter a wasm↔JS crossing. The returned guard decrements the depth on
    /// drop, so early returns keep the counter balanced.
    fn enter(&self) -> Result<DepthGuard<'_>, String> {
        let d = self.depth.fetch_add(1, Ordering::Relaxed);
        if d >= MAX_WASM_JS_DEPTH {
            self.depth.fetch_sub(1, Ordering::Relaxed);
            return Err(format!(
                "wasm<->JS re-entrancy depth exceeded (max {MAX_WASM_JS_DEPTH})"
            ));
        }
        Ok(DepthGuard { table: self })
    }

    /// Retire the table at context teardown. MUST run while the owning
    /// context is still alive (clearing the map frees JS values).
    fn retire(&self) {
        self.alive.store(false, Ordering::Relaxed);
        if let Ok(mut g) = self.fns.lock() {
            g.clear();
        }
    }
}

/// RAII depth counter for [`JsFnTable::enter`].
struct DepthGuard<'a> {
    table: &'a JsFnTable,
}

impl Drop for DepthGuard<'_> {
    fn drop(&mut self) {
        self.table.depth.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Process-wide registry of live per-context JS-fn tables, keyed by the
/// native context pointer: `install_host_fns` publishes, `Context::drop`
/// retires (see [`context_dropped`]).
static TABLES: OnceLock<Mutex<HashMap<usize, Arc<JsFnTable>>>> = OnceLock::new();

fn tables() -> &'static Mutex<HashMap<usize, Arc<JsFnTable>>> {
    TABLES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// KYVELIX-W541A: hosts that installed host fns on a context (weak refs so
/// the registry never keeps a host alive). `context_dropped` uses this to
/// release every module/instance owned by the context on every `WasmHost`,
/// not just the process-wide singleton.
static HOST_OWNERS: OnceLock<Mutex<HashMap<usize, Vec<Weak<WasmHost>>>>> = OnceLock::new();

fn host_owners() -> &'static Mutex<HashMap<usize, Vec<Weak<WasmHost>>>> {
    HOST_OWNERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Retire the JS-fn table owned by `ctx`.
///
/// Called from `Context::drop` BEFORE `JS_FreeContext`, so clearing the
/// table's JS values is legal. After this returns, any wasm instance still
/// holding the table traps with "owning JS context is gone" instead of
/// dereferencing freed memory.
///
/// KYVELIX-W541A: also tears down every wasm module/instance owned by this
/// context (bounded LRU tables otherwise retained them process-wide across
/// tabs/navigations). Contexts are single-threaded, so once the context is
/// dropped none of its wasm ids are reachable from JS.
pub fn context_dropped(ctx: *mut ffi::JSContext) {
    let key = ctx as usize;
    // Clone the Arc out under the lock and drop it after releasing — the
    // drop runs `JsValue` teardown (same pattern as
    // `Context::unregister_host_fns`).
    let table = {
        let Ok(mut g) = tables().lock() else {
            return;
        };
        g.remove(&key)
    };
    if let Some(t) = table {
        t.retire();
    }
    // Release wasm state owned by this context across any host that installed
    // host fns on it (global singleton or per-runtime test hosts).
    let owners = {
        let Ok(mut g) = host_owners().lock() else {
            return;
        };
        g.remove(&key)
    };
    if let Some(list) = owners {
        for weak in list {
            if let Some(host) = weak.upgrade() {
                host.retire_context(key);
            }
        }
    }
}

/// wasmtime store payload: the JS-fn table of the context that instantiated
/// the module. Import closures recover it through `Caller::data`.
struct WasmStoreData {
    fns: Arc<JsFnTable>,
}

// SAFETY: `JsFnTable` is already `Send` (see its SAFETY note); this payload
// adds no new invariant.
unsafe impl Send for WasmStoreData {}

struct WasmInstance {
    store: Store<WasmStoreData>,
    module: Module,
    instance: Instance,
}

impl WasmInstance {
    /// First exported memory (or the one named `hint`).
    fn memory(&mut self, hint: Option<&str>) -> Option<Memory> {
        if let Some(n) = hint {
            if let Some(Extern::Memory(m)) = self.instance.get_export(&mut self.store, n) {
                return Some(m);
            }
        }
        for et in self.module.exports() {
            if matches!(et.ty(), ExternType::Memory(_)) {
                if let Some(Extern::Memory(m)) = self.instance.get_export(&mut self.store, et.name())
                {
                    return Some(m);
                }
            }
        }
        None
    }
}

/// KYVELIX-W541A: bounded per-host wasm tables. Modules/instances are LRU
/// capped so a long-lived context cannot grow wasmtime's heap without bound;
/// JS-created entries also record their owning context and are released in
/// [`context_dropped`].
pub const MAX_WASM_MODULES: usize = 64;
pub const MAX_WASM_INSTANCES: usize = 64;

struct WasmModuleEntry {
    module: Module,
    owner: Option<usize>,
    last_used: u64,
}

struct WasmInstanceEntry {
    inst: Arc<Mutex<WasmInstance>>,
    owner: Option<usize>,
    last_used: u64,
}

/// Snapshot of table occupancy (diagnostics / tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WasmHostStats {
    pub modules: usize,
    pub instances: usize,
}

struct WasmState {
    next_id: u64,
    tick: u64,
    modules: HashMap<u64, WasmModuleEntry>,
    /// Instances are individually locked on purpose: `call` must NOT hold
    /// the process-wide state lock while wasm executes, because a JS import
    /// callback may re-enter `__kyvWasm*` (wasm → JS → wasm) and would
    /// otherwise self-deadlock on the non-reentrant state mutex.
    instances: HashMap<u64, WasmInstanceEntry>,
}

impl WasmState {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn alloc_id(&mut self) -> Result<u64, String> {
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).ok_or("wasm id overflow")?;
        Ok(id)
    }
}

/// wasmtime-backed WASM host: compiles modules, instantiates them, and calls
/// exported functions. Shared as `Arc<WasmHost>` inside host-fn closures.
pub struct WasmHost {
    engine: Engine,
    state: Mutex<WasmState>,
}

impl WasmHost {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            engine: Engine::default(),
            state: Mutex::new(WasmState {
                next_id: 1,
                tick: 0,
                modules: HashMap::new(),
                instances: HashMap::new(),
            }),
        })
    }

    /// Current module/instance table sizes.
    pub fn stats(&self) -> WasmHostStats {
        match self.state.lock() {
            Ok(st) => WasmHostStats {
                modules: st.modules.len(),
                instances: st.instances.len(),
            },
            Err(_) => WasmHostStats::default(),
        }
    }

    /// Drop every module/instance owned by `owner` (a native context key).
    fn retire_context(&self, owner: usize) {
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        let mod_ids: Vec<u64> = st
            .modules
            .iter()
            .filter(|(_, e)| e.owner == Some(owner))
            .map(|(id, _)| *id)
            .collect();
        for id in mod_ids {
            st.modules.remove(&id);
        }
        let inst_ids: Vec<u64> = st
            .instances
            .iter()
            .filter(|(_, e)| e.owner == Some(owner))
            .map(|(id, _)| *id)
            .collect();
        for id in inst_ids {
            st.instances.remove(&id);
        }
    }

    fn evict_lru_modules(st: &mut WasmState) {
        while st.modules.len() > MAX_WASM_MODULES {
            let Some(oldest) = st
                .modules
                .iter()
                .min_by_key(|(id, e)| (e.last_used, **id))
                .map(|(id, _)| *id)
            else {
                break;
            };
            st.modules.remove(&oldest);
        }
    }

    fn evict_lru_instances(st: &mut WasmState) {
        while st.instances.len() > MAX_WASM_INSTANCES {
            let Some(oldest) = st
                .instances
                .iter()
                .min_by_key(|(id, e)| (e.last_used, **id))
                .map(|(id, _)| *id)
            else {
                break;
            };
            st.instances.remove(&oldest);
        }
    }

    /// `WebAssembly.validate(bytes)`.
    pub fn validate(&self, bytes: &[u8]) -> bool {
        Module::validate(&self.engine, bytes).is_ok()
    }

    /// `WebAssembly.compile(bytes)` → module id. Accepts binary wasm (and,
    /// with wasmtime's `wat` feature, wat text). Standalone (no owning
    /// context): retained until LRU-evicted.
    pub fn compile(&self, bytes: &[u8]) -> Result<u64, String> {
        self.compile_with_owner(None, bytes)
    }

    fn compile_with_owner(&self, owner: Option<usize>, bytes: &[u8]) -> Result<u64, String> {
        let module =
            Module::new(&self.engine, bytes).map_err(|e| format!("wasm compile error: {e}"))?;
        let mut st = self.state.lock().map_err(|_| "wasm state poisoned")?;
        let id = st.alloc_id()?;
        let tick = st.next_tick();
        st.modules.insert(
            id,
            WasmModuleEntry {
                module,
                owner,
                last_used: tick,
            },
        );
        Self::evict_lru_modules(&mut st);
        Ok(id)
    }

    /// Export list of a compiled module: `[{"name":..,"kind":..}]`.
    pub fn exports(&self, module_id: u64) -> Result<Json, String> {
        let mut st = self.state.lock().map_err(|_| "wasm state poisoned")?;
        let tick = st.next_tick();
        let entry = st
            .modules
            .get_mut(&module_id)
            .ok_or("unknown wasm module id")?;
        entry.last_used = tick;
        Ok(json!(entry
            .module
            .exports()
            .map(|e| json!({ "name": e.name(), "kind": kind_name(&e.ty()) }))
            .collect::<Vec<_>>()))
    }

    /// `WebAssembly.instantiate(moduleId, imports)` → instance id.
    ///
    /// Standalone entry point with no JS realm attached: `jsId` imports
    /// trap with "owning JS context is gone". The JS-facing path goes
    /// through `install_host_fns`' `__kyvWasmInstantiate`, which supplies
    /// the per-context [`JsFnTable`].
    ///
    /// `imports` is `{ "<module>": { "<name>": spec } }` where spec is
    /// `{"kind":"func","params":[..],"results":[..]}` (host stub that traps
    /// with a clear message), `{"kind":"global","type":"i32","value":n}`,
    /// or `{"kind":"memory","min":pages,"max"?:pages}`.
    pub fn instantiate(&self, module_id: u64, imports: &Json) -> Result<u64, String> {
        self.instantiate_with(&Arc::new(JsFnTable::detached()), None, module_id, imports)
    }

    /// Instantiate with an owning JS-fn table, enabling `jsId` imports
    /// (`{"kind":"func","jsId":N,...}` → call JS function N on `fns`'
    /// context). The state lock is released before the module's start
    /// function runs, so a start function may re-enter `__kyvWasm*`.
    fn instantiate_with(
        &self,
        fns: &Arc<JsFnTable>,
        owner: Option<usize>,
        module_id: u64,
        imports: &Json,
    ) -> Result<u64, String> {
        let module = {
            let mut st = self.state.lock().map_err(|_| "wasm state poisoned")?;
            let tick = st.next_tick();
            let entry = st
                .modules
                .get_mut(&module_id)
                .ok_or("unknown wasm module id")?;
            entry.last_used = tick;
            entry.module.clone()
        };
        let mut store = Store::new(&self.engine, WasmStoreData { fns: Arc::clone(fns) });
        let mut linker: Linker<WasmStoreData> = Linker::new(&self.engine);
        define_imports(&mut linker, &mut store, &module, imports)?;
        let instance = linker
            .instantiate(&mut store, &module)
            .map_err(|e| format!("wasm instantiate error: {}", flat_err(&e)))?;
        let mut st = self.state.lock().map_err(|_| "wasm state poisoned")?;
        let id = st.alloc_id()?;
        let tick = st.next_tick();
        st.instances.insert(
            id,
            WasmInstanceEntry {
                inst: Arc::new(Mutex::new(WasmInstance { store, module, instance })),
                owner,
                last_used: tick,
            },
        );
        Self::evict_lru_instances(&mut st);
        Ok(id)
    }

    /// Instance handle for `id` (the process-wide lock is released
    /// immediately — wasm execution must not run under it).
    fn instance(&self, id: u64) -> Result<Arc<Mutex<WasmInstance>>, String> {
        let mut st = self.state.lock().map_err(|_| "wasm state poisoned")?;
        let tick = st.next_tick();
        let entry = st.instances.get_mut(&id).ok_or("unknown wasm instance id")?;
        entry.last_used = tick;
        Ok(Arc::clone(&entry.inst))
    }

    /// Call an exported function: `call(instanceId, name, argsJson)` →
    /// JSON array of results.
    ///
    /// The process-wide state lock is NOT held while wasm executes (a JS
    /// import callback may re-enter `__kyvWasm*`). Re-entering the *same*
    /// instance while it runs would alias `&mut Store`, which wasmtime
    /// forbids — that is refused with a clear error rather than deadlocking
    /// or corrupting memory.
    pub fn call(&self, instance_id: u64, name: &str, args: &Json) -> Result<Json, String> {
        let args: Vec<WasmVal> = args
            .as_array()
            .ok_or("wasm call args must be a JSON array")?
            .iter()
            .map(WasmVal::from_json)
            .collect::<Result<_, _>>()?;
        let shared = self.instance(instance_id)?;
        let mut inst = shared.try_lock().map_err(|_| {
            format!(
                "wasm instance {instance_id} is already executing \
                 (recursive wasm->JS->wasm into the same instance is not supported)"
            )
        })?;
        // Field-split through the guard's Deref: the export lookup borrows
        // `store` mutably while `instance` stays borrowed for the call.
        let WasmInstance { store, instance, .. } = &mut *inst;
        let func = match instance.get_export(&mut *store, name) {
            Some(Extern::Func(f)) => f,
            Some(_) => return Err(format!("wasm export '{name}' is not a function")),
            None => return Err(format!("wasm export '{name}' not found")),
        };
        let ty = func.ty(&*store);
        let params: Vec<Val> = args.iter().map(|a| a.to_val()).collect();
        if params.len() != ty.params().len() {
            return Err(format!(
                "wasm export '{name}' expects {} args, got {}",
                ty.params().len(),
                params.len()
            ));
        }
        let mut results = vec![Val::I32(0); ty.results().len()];
        // Flattened (single-line) so the cause fits inside QuickJS's
        // 255-char host-fn error budget.
        func.call(&mut *store, &params, &mut results)
            .map_err(|e| format!("wasm trap in '{name}': {}", flat_err(&e)))?;
        Ok(json!(results
            .iter()
            .filter_map(WasmVal::from_val)
            .map(|v| v.to_json())
            .collect::<Vec<_>>()))
    }

    /// Exported memory size in pages.
    pub fn mem_size(&self, instance_id: u64) -> Result<u64, String> {
        let shared = self.instance(instance_id)?;
        let mut inst = shared.lock().map_err(|_| "wasm instance poisoned")?;
        let mem = inst.memory(None).ok_or("wasm instance has no exported memory")?;
        Ok(mem.size(&inst.store))
    }

    /// Grow memory by `delta` pages → previous size in pages.
    pub fn mem_grow(&self, instance_id: u64, delta: u64) -> Result<u64, String> {
        let shared = self.instance(instance_id)?;
        let mut inst = shared.lock().map_err(|_| "wasm instance poisoned")?;
        let mem = inst.memory(None).ok_or("wasm instance has no exported memory")?;
        mem.grow(&mut inst.store, delta)
            .map_err(|e| format!("wasm memory.grow failed: {e}"))
    }

    /// Read `len` bytes at `offset` → JSON array of byte values.
    pub fn mem_read(&self, instance_id: u64, offset: usize, len: usize) -> Result<Json, String> {
        let shared = self.instance(instance_id)?;
        let mut inst = shared.lock().map_err(|_| "wasm instance poisoned")?;
        let mem = inst.memory(None).ok_or("wasm instance has no exported memory")?;
        let data = mem.data(&inst.store);
        let end = offset.checked_add(len).ok_or("wasm mem_read overflow")?;
        if end > data.len() {
            return Err(format!(
                "wasm mem_read out of bounds: [{offset}..{end}) of {}",
                data.len()
            ));
        }
        Ok(json!(&data[offset..end]))
    }

    /// Write bytes at `offset`.
    pub fn mem_write(&self, instance_id: u64, offset: usize, bytes: &[u8]) -> Result<(), String> {
        let shared = self.instance(instance_id)?;
        let mut inst = shared.lock().map_err(|_| "wasm instance poisoned")?;
        let mem = inst.memory(None).ok_or("wasm instance has no exported memory")?;
        let data = mem.data_mut(&mut inst.store);
        let end = offset.checked_add(bytes.len()).ok_or("wasm mem_write overflow")?;
        if end > data.len() {
            return Err(format!(
                "wasm mem_write out of bounds: [{offset}..{end}) of {}",
                data.len()
            ));
        }
        data[offset..end].copy_from_slice(bytes);
        Ok(())
    }

    /// Register the `__kyvWasm*` host fns on a context through the
    /// engine-agnostic seam (non-enumerable globals; the prelude's
    /// `WebAssembly` object forwards to them when present).
    ///
    /// Also creates this context's [`JsFnTable`] and publishes it for
    /// `Context::drop` to retire. Requires the QuickJS backend: the native
    /// context pointer is recovered through the seam's `as_any` downcast
    /// hook, so no engine type crosses the seam. Backends with a native
    /// WASM engine (V8) report an error here and keep their own.
    pub fn install_host_fns(self: &Arc<Self>, ctx: &mut dyn JsContextHandle) -> Result<(), String> {
        // KYVELIX-W93A: recover the native context pointer through the
        // seam's downcast hook (`raw_ctx` is valid while the owning context
        // lives). This is the only engine-specific step, and it stays
        // inside jsrt.
        let raw_ctx = ctx
            .global()
            .as_any()
            .downcast_ref::<QuickJsValueHandle>()
            .ok_or_else(|| {
                "wasm host fns: not the QuickJS backend (WASM is served natively)".to_string()
            })?
            .raw_ctx();
        // Register this context as an owner of `self` so `context_dropped`
        // can tear down its modules/instances (bounded tables + no
        // cross-context retention).
        if let Ok(mut g) = host_owners().lock() {
            g.entry(raw_ctx as usize).or_default().push(Arc::downgrade(self));
        }
        // Publish (or re-adopt) this context's table. Re-installing on a
        // context that already has a live table reuses it: replacing it
        // would orphan the old table's Arc, and an instance still holding
        // it could outlive the context with no one left to retire it.
        let table = {
            let mut g = tables().lock().map_err(|_| "wasm js-fn table registry poisoned")?;
            match g.get(&(raw_ctx as usize)) {
                Some(existing) if existing.alive.load(Ordering::Relaxed) => Arc::clone(existing),
                _ => {
                    let t = Arc::new(JsFnTable::new(raw_ctx));
                    g.insert(raw_ctx as usize, Arc::clone(&t));
                    t
                }
            }
        };
        // `__kyvWasmRegFn(fn) -> id`: register a JS function as a wasm
        // import callback; the id goes into the import spec as `jsId`.
        let t = Arc::clone(&table);
        ctx.register_fn(
            "__kyvWasmRegFn",
            1,
            Box::new(move |_ctx, args| {
                let f = args.first().ok_or("missing function arg")?;
                let native = f
                    .as_any()
                    .downcast_ref::<QuickJsValueHandle>()
                    .ok_or("__kyvWasmRegFn: not a QuickJS value")?;
                if !native.is_function_value() {
                    return Err("__kyvWasmRegFn: argument is not a function".into());
                }
                // Reference-count the function into the table so it stays
                // callable after the caller drops its own reference.
                let dup = unsafe { ffi::JS_DupValue(native.raw_ctx(), native.raw_value()) };
                let Some(cctx) = std::ptr::NonNull::new(native.raw_ctx()) else {
                    return Err("__kyvWasmRegFn: null JS context".into());
                };
                t.register(JsValue::from_raw(cctx, dup)).map(|id| json!(id))
            }),
        )?;
        // `__kyvWasmCallJs(id, argsJson) -> json`: invoke a registered JS
        // import callback directly — the same path the wasm import closure
        // takes, exposed for the prelude and tests.
        let t = Arc::clone(&table);
        ctx.register_fn(
            "__kyvWasmCallJs",
            2,
            Box::new(move |_ctx, args| {
                let id = args.first().ok_or("missing function id")?.to_json();
                let id = id.as_u64().ok_or("function id must be a number")?;
                let arg_json = args.get(1).map(|v| v.to_json()).unwrap_or(Json::Null);
                let arg_list: Vec<Json> = match arg_json {
                    Json::Array(a) => a,
                    Json::Null => Vec::new(),
                    other => vec![other],
                };
                t.call_fn(id, &arg_list).map(Json::Array)
            }),
        )?;
        let host = Arc::clone(self);
        ctx.register_fn(
            "__kyvWasmValidate",
            1,
            Box::new(move |_ctx, args| {
                let bytes = json_to_bytes(&args.first().ok_or("missing bytes arg")?.to_json())?;
                Ok(Json::Bool(host.validate(&bytes)))
            }),
        )?;
        let host = Arc::clone(self);
        let owner = raw_ctx as usize;
        ctx.register_fn(
            "__kyvWasmCompile",
            1,
            Box::new(move |_ctx, args| {
                let bytes = json_to_bytes(&args.first().ok_or("missing bytes arg")?.to_json())?;
                host.compile_with_owner(Some(owner), &bytes).map(|id| json!(id))
            }),
        )?;
        let host = Arc::clone(self);
        ctx.register_fn(
            "__kyvWasmExports",
            1,
            Box::new(move |_ctx, args| {
                let id = args.first().ok_or("missing module id")?.to_json();
                let id = id.as_u64().ok_or("module id must be a number")?;
                host.exports(id)
            }),
        )?;
        let host = Arc::clone(self);
        let t = Arc::clone(&table);
        ctx.register_fn(
            "__kyvWasmInstantiate",
            2,
            Box::new(move |_ctx, args| {
                let id = args.first().ok_or("missing module id")?.to_json();
                let id = id.as_u64().ok_or("module id must be a number")?;
                let imports = args.get(1).map(|v| v.to_json()).unwrap_or(Json::Null);
                // The module's start function can call JS imports, so the
                // wasm<->JS depth guard is armed for the whole instantiate.
                let _guard = t.enter()?;
                host.instantiate_with(&t, Some(owner), id, &imports).map(|iid| json!(iid))
            }),
        )?;
        let host = Arc::clone(self);
        let t = Arc::clone(&table);
        ctx.register_fn(
            "__kyvWasmCall",
            3,
            Box::new(move |_ctx, args| {
                let iid = args.first().ok_or("missing instance id")?.to_json();
                let iid = iid.as_u64().ok_or("instance id must be a number")?;
                let name = args.get(1).ok_or("missing export name")?.to_json();
                let name = name.as_str().ok_or("export name must be a string")?.to_string();
                let fargs = args.get(2).map(|v| v.to_json()).unwrap_or(Json::Null);
                // Arm the wasm<->JS depth guard across the call so a
                // callback that re-enters wasm is counted.
                let _guard = t.enter()?;
                host.call(iid, &name, &fargs)
            }),
        )?;
        let host = Arc::clone(self);
        ctx.register_fn(
            "__kyvWasmMemSize",
            1,
            Box::new(move |_ctx, args| {
                let iid = args.first().ok_or("missing instance id")?.to_json();
                let iid = iid.as_u64().ok_or("instance id must be a number")?;
                host.mem_size(iid).map(|p| json!(p))
            }),
        )?;
        let host = Arc::clone(self);
        ctx.register_fn(
            "__kyvWasmMemGrow",
            2,
            Box::new(move |_ctx, args| {
                let iid = args.first().ok_or("missing instance id")?.to_json();
                let iid = iid.as_u64().ok_or("instance id must be a number")?;
                let delta = args.get(1).ok_or("missing delta")?.to_json();
                let delta = delta.as_u64().ok_or("delta must be a number")?;
                host.mem_grow(iid, delta).map(|p| json!(p))
            }),
        )?;
        let host = Arc::clone(self);
        ctx.register_fn(
            "__kyvWasmMemRead",
            3,
            Box::new(move |_ctx, args| {
                let iid = args.first().ok_or("missing instance id")?.to_json();
                let iid = iid.as_u64().ok_or("instance id must be a number")?;
                let offset = args.get(1).ok_or("missing offset")?.to_json();
                let offset = offset.as_u64().ok_or("offset must be a number")? as usize;
                let len = args.get(2).ok_or("missing len")?.to_json();
                let len = len.as_u64().ok_or("len must be a number")? as usize;
                host.mem_read(iid, offset, len)
            }),
        )?;
        let host = Arc::clone(self);
        ctx.register_fn(
            "__kyvWasmMemWrite",
            3,
            Box::new(move |_ctx, args| {
                let iid = args.first().ok_or("missing instance id")?.to_json();
                let iid = iid.as_u64().ok_or("instance id must be a number")?;
                let offset = args.get(1).ok_or("missing offset")?.to_json();
                let offset = offset.as_u64().ok_or("offset must be a number")? as usize;
                let bytes = json_to_bytes(&args.get(2).ok_or("missing bytes")?.to_json())?;
                host.mem_write(iid, offset, &bytes).map(|_| Json::Bool(true))
            }),
        )?;
        Ok(())
    }
}

/// Process-wide wasm host singleton (module/instance ids are global).
pub fn global_host() -> Arc<WasmHost> {
    static HOST: OnceLock<Arc<WasmHost>> = OnceLock::new();
    HOST.get_or_init(|| Arc::new(WasmHost::new().expect("wasmtime engine init failed"))).clone()
}

/// Bytes from a JS value's JSON form: array of byte numbers, or a string
/// (char codes & 0xff — latin1-safe for wasm binaries passed as text).
fn json_to_bytes(v: &Json) -> Result<Vec<u8>, String> {
    match v {
        Json::Array(arr) => arr
            .iter()
            .map(|b| {
                b.as_u64()
                    .and_then(|n| u8::try_from(n).ok())
                    .ok_or_else(|| "byte array entries must be 0..=255".to_string())
            })
            .collect(),
        Json::String(s) => Ok(s.chars().map(|c| (c as u32 & 0xff) as u8).collect()),
        _ => Err("wasm bytes must be an array of numbers or a string".into()),
    }
}

fn define_imports(
    linker: &mut Linker<WasmStoreData>,
    store: &mut Store<WasmStoreData>,
    module: &Module,
    imports: &Json,
) -> Result<(), String> {
    let Some(obj) = imports.as_object() else {
        if imports.is_null() {
            return Ok(());
        }
        return Err("wasm imports must be an object".into());
    };
    for (mod_name, fields) in obj {
        let Some(fields) = fields.as_object() else { continue };
        for (name, spec) in fields {
            let kind = spec.get("kind").and_then(|k| k.as_str()).unwrap_or("");
            match kind {
                "func" => {
                    // The declared signature comes from the module's own
                    // import declaration whenever it has one: a prelude that
                    // only knows "this import is JS function N"
                    // (`{"kind":"func","jsId":N}`) must still link with the
                    // right type. `params`/`results` in the spec are an
                    // optional override for imports the module does not
                    // declare (which cannot link anyway).
                    let declared = module
                        .imports()
                        .find(|i| i.module() == mod_name.as_str() && i.name() == name.as_str());
                    let (pty, rty): (Vec<ValType>, Vec<ValType>) = match declared {
                        Some(it) => match it.ty() {
                            ExternType::Func(fty) => (fty.params().collect(), fty.results().collect()),
                            other => {
                                return Err(format!(
                                    "wasm import '{mod_name}.{name}' is a {} in the module, not a function",
                                    kind_name(&other)
                                ))
                            }
                        },
                        None => {
                            let params = spec.get("params").and_then(|p| p.as_array()).cloned().unwrap_or_default();
                            let results = spec.get("results").and_then(|p| p.as_array()).cloned().unwrap_or_default();
                            let pty: Result<Vec<ValType>, String> = params
                                .iter()
                                .map(|p| ty_from_str(p.as_str().ok_or("param type must be a string")?))
                                .collect();
                            let rty: Result<Vec<ValType>, String> = results
                                .iter()
                                .map(|p| ty_from_str(p.as_str().ok_or("result type must be a string")?))
                                .collect();
                            (pty?, rty?)
                        }
                    };
                    let fty = FuncType::new(store.engine(), pty, rty);
                    // KYVELIX-W93A: a `jsId` spec bridges this import to a
                    // JS function registered on the owning context (via
                    // `__kyvWasmRegFn`); anything else keeps the trapping
                    // stub from W87B.
                    let js_id = spec.get("jsId").and_then(|v| v.as_u64());
                    let f = if let Some(js_id) = js_id {
                        let fns = Arc::clone(&store.data().fns);
                        // Owned copy of the declared result types: the
                        // closure coerces the JS return values into them.
                        let rty: Vec<ValType> = fty.results().collect();
                        Func::new(&mut *store, fty, move |_caller, params, results| {
                            call_js_import(&fns, js_id, &rty, params, results)
                        })
                    } else {
                        Func::new(&mut *store, fty, |_caller, _params, _results| {
                            Err(anyhow::anyhow!(
                                "KYVELIX-W87B: calling a JS-provided wasm import is not yet supported"
                            ))
                        })
                    };
                    linker
                        .define(&*store, mod_name, name, f)
                        .map_err(|e| format!("wasm import define '{mod_name}.{name}': {}", flat_err(&e)))?;
                }
                "global" => {
                    let ty = ty_from_str(
                        spec.get("type").and_then(|t| t.as_str()).unwrap_or("i32"),
                    )?;
                    let val = match spec.get("value") {
                        Some(v) => WasmVal::from_json(v)?,
                        None => WasmVal::I32(0),
                    };
                    let val = match ty {
                        ValType::I32 => Val::I32(match val { WasmVal::I32(v) => v, WasmVal::I64(v) => v as i32, WasmVal::F32(v) => v as i32, WasmVal::F64(v) => v as i32 }),
                        ValType::I64 => Val::I64(match val { WasmVal::I64(v) => v, WasmVal::I32(v) => v as i64, WasmVal::F32(v) => v as i64, WasmVal::F64(v) => v as i64 }),
                        ValType::F32 => Val::F32(match val { WasmVal::F32(v) => v.to_bits(), WasmVal::F64(v) => (v as f32).to_bits(), WasmVal::I32(v) => (v as f32).to_bits(), WasmVal::I64(v) => (v as f32).to_bits() }),
                        ValType::F64 => Val::F64(match val { WasmVal::F64(v) => v.to_bits(), WasmVal::F32(v) => (v as f64).to_bits(), WasmVal::I32(v) => (v as f64).to_bits(), WasmVal::I64(v) => (v as f64).to_bits() }),
                        _ => return Err("unsupported global type".into()),
                    };
                    let g = Global::new(&mut *store, GlobalType::new(ty, Mutability::Const), val)
                        .map_err(|e| format!("wasm global create: {e}"))?;
                    linker
                        .define(&*store, mod_name, name, g)
                        .map_err(|e| format!("wasm import define '{mod_name}.{name}': {}", flat_err(&e)))?;
                }
                "memory" => {
                    let min = spec.get("min").and_then(|m| m.as_u64()).unwrap_or(1);
                    let max = spec.get("max").and_then(|m| m.as_u64());
                    let min = u32::try_from(min).map_err(|_| "memory min too large")?;
                    let max = max.map(|m| u32::try_from(m).map_err(|_| "memory max too large")).transpose()?;
                    let mt = MemoryType::new(min, max);
                    let mem =
                        Memory::new(&mut *store, mt).map_err(|e| format!("wasm memory create: {e}"))?;
                    linker
                        .define(&*store, mod_name, name, mem)
                        .map_err(|e| format!("wasm import define '{mod_name}.{name}': {}", flat_err(&e)))?;
                }
                other => {
                    return Err(format!(
                        "unsupported wasm import kind '{other}' for '{mod_name}.{name}'"
                    ))
                }
            }
        }
    }
    Ok(())
}

/// Flatten an anyhow error chain into ONE line.
///
/// QuickJS caps every host-function error message at 255 characters
/// (`JS_ThrowError2` formats into `char buf[256]`), and wasmtime's trap text
/// is multi-line, so an unflattened chain spends the whole budget on
/// backtrace padding and the bridge's cause — the interesting part — is cut
/// off. Newlines become spaces and causes are joined with `": "`, so a trap
/// that crossed a JS callback still names it.
fn flat_err(e: &anyhow::Error) -> String {
    e.chain()
        .map(|c| c.to_string().replace('\n', " "))
        .collect::<Vec<_>>()
        .join(": ")
}

/// Bridge one wasm import call into JS: marshal the wasm params to JSON,
/// call the registered JS function on the owning context, and marshal the
/// results back into the declared wasm result types.
///
/// Runs inside a wasmtime host closure, so failures become wasm traps.
fn call_js_import(
    fns: &Arc<JsFnTable>,
    js_id: u64,
    result_types: &[ValType],
    params: &[Val],
    results: &mut [Val],
) -> Result<(), anyhow::Error> {
    if !fns.alive.load(Ordering::Relaxed) {
        anyhow::bail!("wasm import: owning JS context is gone");
    }
    let _guard = fns.enter().map_err(anyhow::Error::msg)?;
    let args: Vec<Json> = params
        .iter()
        .map(|v| {
            WasmVal::from_val(v)
                .map(|w| w.to_json())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "wasm import: unsupported parameter type \
                         (only i32/i64/f32/f64 bridge to JS)"
                    )
                })
        })
        .collect::<Result<_, _>>()?;
    let rets = fns.call_fn(js_id, &args).map_err(anyhow::Error::msg)?;
    // A void import (`results: []`) ignores whatever JS returns; otherwise
    // the callback must return exactly one value per declared result.
    if !results.is_empty() {
        if rets.len() != results.len() {
            anyhow::bail!(
                "wasm import JS callback returned {} value(s), wasm expects {}",
                rets.len(),
                results.len()
            );
        }
        for (slot, (json, ty)) in results.iter_mut().zip(rets.iter().zip(result_types)) {
            *slot = json_to_typed_val(json, ty).map_err(anyhow::Error::msg)?;
        }
    }
    Ok(())
}

/// Coerce a JSON value to a declared wasm result type. JS return values are
/// untyped, but wasmtime requires the exact `Val` variant (and `Val::F32`/
/// `Val::F64` carry bit patterns, not floats).
fn json_to_typed_val(v: &Json, ty: &ValType) -> Result<Val, String> {
    let num = |what: &str| -> Result<f64, String> {
        v.as_f64()
            .ok_or_else(|| format!("wasm import {what} result must be a number, got {v}"))
    };
    match ty {
        ValType::I32 => Ok(Val::I32(num("i32")? as i32)),
        ValType::I64 => Ok(Val::I64(num("i64")? as i64)),
        ValType::F32 => Ok(Val::F32((num("f32")? as f32).to_bits())),
        ValType::F64 => Ok(Val::F64(num("f64")?.to_bits())),
        _ => Err("unsupported wasm import result type (only i32/i64/f32/f64 bridge to JS)".into()),
    }
}
