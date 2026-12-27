//! QuickJS-NG backend implementation of the engine-agnostic traits.

/// KYVELIX-W82C — engine conformance shims (Iterator helpers, Date set*,
/// DataView getters), installed per context at creation.
pub(crate) mod shims;
/// KYVELIX-W377A — lazy dom-prelude unit for the QuickJS backend.
pub(crate) mod lazy_unit;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::classify::convert_exception;
use crate::engine::{
    EngineFeature, InstallMode, JsContextHandle, JsEngine, JsError, JsEventLoop, JsRuntimeHandle, JsValueHandle,
    PreludeBytecode, PreludeCacheStats, RuntimeOptions, TimerHandle, WebApiRegistry,
};
use crate::ffi;
use crate::protocol::RemoteObject;
use crate::value::JsValue;
use crate::runtime::Runtime;
use crate::context::Context;
use crate::snapshot::{PreludeBytecode as QuickJsPreludeBytecode, InstallMode as SnapshotInstallMode};

/// Wrapper to make Arc<QuickJsPreludeBytecode> implement the engine-agnostic PreludeBytecode trait.
struct PreludeBytecodeWrapper(Arc<QuickJsPreludeBytecode>);

impl PreludeBytecode for PreludeBytecodeWrapper {
    fn key(&self) -> crate::engine::PreludeKey {
        let k = self.0.key();
        crate::engine::PreludeKey {
            hash: k.hash(),
            source_len: k.source_len(),
        }
    }
    fn bytecode_len(&self) -> usize {
        self.0.bytecode_len()
    }
    fn filename(&self) -> &str {
        self.0.filename()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn convert_install_mode(mode: SnapshotInstallMode) -> InstallMode {
    match mode {
        SnapshotInstallMode::Bytecode => InstallMode::Bytecode,
        SnapshotInstallMode::Fallback => InstallMode::Fallback,
        SnapshotInstallMode::Direct => InstallMode::Direct,
    }
}

/// QuickJS engine implementation.
#[derive(Debug, Default)]
pub struct QuickJsEngine;

impl JsEngine for QuickJsEngine {
    fn name(&self) -> &'static str {
        "quickjs"
    }

    fn new_runtime(&self, options: RuntimeOptions) -> Result<Box<dyn JsRuntimeHandle>, JsError> {
        // KYVELIX-W64-GC: resolve the engine-agnostic `None`s against the
        // engine path's defaults instead of passing `0` (which means
        // *unlimited memory* and *no stack guard* to QuickJS — an unguarded
        // deep recursion segfaults the whole process). KYVELIX-WKA13: the
        // engine-path memory default is now a 1 GiB per-page budget (was
        // unlimited) so a hostile page cannot OOM the host; override with
        // `KYVELIX_JS_MEMORY_LIMIT_MB`.
        let memory_limit = options
            .memory_limit
            .unwrap_or_else(crate::runtime::engine_default_memory_limit);
        let rt = Runtime::with_options(crate::runtime::RuntimeOptions {
            memory_limit,
            max_stack_size: options
                .max_stack_size
                .unwrap_or_else(crate::runtime::engine_default_max_stack_size),
            can_block: false,
        })
        .map_err(|e| JsError::Engine(e.to_string()))?;
        // KYVELIX-WKA13: name the effective engine memory budget once per
        // runtime when `KYVELIX_MEM_GUARD_LOG=1` (silent otherwise).
        if memory_limit > 0 {
            crate::mem_guard::note_limit("quickjs", memory_limit);
        }
        // KYVELIX-W83A: engine-path default ON — page scripts parsed here get
        // property-level source locs so Error.stack matches Chrome/V8
        // (fingerprint probes read error.stack line:col). `Runtime::new()`
        // keeps it OFF so qjsc-lite/precompiled blobs stay byte-stable.
        rt.set_prop_source_loc(true);
        Ok(Box::new(QuickJsRuntime { inner: rt }))
    }

    fn supports(&self, feature: EngineFeature) -> bool {
        match feature {
            // KYVELIX-W87B: QuickJS-NG has no WASM engine; with the
            // `wasm-wasmtime` feature the WebAssembly surface is served by
            // wasmtime through the host-fn seam (crates/jsrt/src/wasm.rs).
            EngineFeature::Wasm => cfg!(feature = "wasm-wasmtime"),
            EngineFeature::NodeApi => false,
            EngineFeature::Inspector => false,
            EngineFeature::SharedArrayBuffer => false,
            EngineFeature::BigInt => true,
            EngineFeature::TopLevelAwait => true,
        }
    }

    fn create_event_loop(&self) -> Box<dyn JsEventLoop> {
        Box::new(QuickJsEventLoop::new())
    }

    fn create_web_api_registry(&self) -> Box<dyn WebApiRegistry> {
        Box::new(QuickJsWebApiRegistry)
    }

    fn compile_prelude(
        &self,
        ctx: &mut dyn JsContextHandle,
        source: &str,
        filename: &str,
    ) -> Option<Box<dyn PreludeBytecode>> {
        // KYVELIX-W60: route through the process-wide cache. The old call went
        // straight to `compile_for_handle`, so every target re-compiled the
        // 2.4 MB dom prelude (~64 ms) even though `PreludeCache` existed and
        // the log's cache counters stayed {entries:0}. `compile_cached` hits
        // the in-memory cache on the second and later targets and publishes
        // the blob to the on-disk cache for later boots.
        //
        // KYVELIX-W167A: that on-disk tier is now the shared content-addressed
        // `prelude_disk::PreludeDiskCache` (the `KYAOT` format the AOT
        // backend pioneered), so a *cold* boot — new process, empty memory —
        // also skips the parse+compile: `lookup` checks memory, then the
        // verified disk blob, and only a real miss compiles and publishes.
        // `KYVELIX_PRELUDE_DISK_CACHE=0` turns the disk tier off (the memory
        // cache and `KYVELIX_PRELUDE_CACHE=0` are untouched by it).
        crate::snapshot::compile_cached(ctx, source, filename)
            .map(|arc| Box::new(PreludeBytecodeWrapper(arc)) as Box<dyn PreludeBytecode>)
    }

    fn install_prelude(
        &self,
        ctx: &mut dyn JsContextHandle,
        bytecode: &dyn PreludeBytecode,
        source: &str,
    ) -> Result<InstallMode, String> {
        // Downcast to QuickJS-specific bytecode
        let wrapper = bytecode
            .as_any()
            .downcast_ref::<PreludeBytecodeWrapper>()
            .ok_or_else(|| "PreludeBytecode is not from QuickJS backend".to_string())?;
        // The blob is verified before it ever reaches here (the disk tier
        // checks magic, key, lengths and checksum on load), and
        // `install_for_handle` still falls back to evaluating `source` if a
        // verified blob cannot be deserialized — so a bad cache degrades to
        // today's cost, never to a different world.
        let mode = crate::snapshot::install_for_handle(ctx, &wrapper.0, source)?;
        // KYVELIX-W755A: re-apply the engine extras fixups (Intl) — a prelude
        // installed here (the fp prelude) may have replaced `Intl` wholesale.
        crate::engine_extras::run_fixups(ctx);
        Ok(convert_install_mode(mode))
    }

    fn prelude_cache_enabled(&self) -> bool {
        // KYVELIX-W62-SEAM: the `KYVELIX_PRELUDE_CACHE=0` escape hatch is read
        // here (inside jsrt) and surfaced through the engine-agnostic seam,
        // so `cdp` never names the QuickJS-specific cache stat.
        crate::snapshot::cache_enabled()
    }

    fn prelude_cache_stats(&self) -> Option<PreludeCacheStats> {
        // Map the QuickJS cache counters onto the engine-agnostic struct.
        // The QuickJS cache has no tier-1 baked registry, so `baked_hits`
        // is 0 (KYVELIX-W180A).
        let s = crate::snapshot::PreludeCache::shared().stats();
        Some(PreludeCacheStats {
            entries: s.entries,
            bytes: s.bytes,
            memory_hits: s.memory_hits,
            disk_hits: s.disk_hits,
            baked_hits: 0,
            compiles: s.compiles,
        })
    }
}

/// QuickJS runtime wrapper.
pub struct QuickJsRuntime {
    inner: Runtime,
}

impl QuickJsRuntime {
    /// KYVELIX-W427A: wrap an existing [`Runtime`] (diagnostics / examples
    /// that need both the engine-agnostic context handle and the full
    /// `JS_ComputeMemoryUsage` breakdown).
    pub fn from_runtime(inner: Runtime) -> Self {
        Self { inner }
    }

    /// Full QuickJS allocator accounting (`JS_ComputeMemoryUsage`).
    pub fn used_memory(&self) -> crate::runtime::MemoryUsage {
        self.inner.used_memory()
    }

    /// Raw runtime pointer (borrowed) for diagnostics.
    pub fn raw_rt(&self) -> *mut ffi::JSRuntime {
        self.inner.raw_rt()
    }
}

// SAFETY: QuickJS runtime is not thread-safe, but we only use it from a single thread per runtime.
// The JsRuntimeHandle trait requires Send+Sync for the trait object, but we ensure single-threaded access.
unsafe impl Send for QuickJsRuntime {}
unsafe impl Sync for QuickJsRuntime {}

impl JsRuntimeHandle for QuickJsRuntime {
    fn new_context(&self) -> Result<Box<dyn JsContextHandle>, JsError> {
        let ctx = self
            .inner
            .new_context()
            .map_err(|e| JsError::Engine(e.to_string()))?;
        Ok(Box::new(QuickJsContext { inner: ctx }))
    }

    fn heap_bytes(&self) -> Option<u64> {
        // `JS_ComputeMemoryUsage` is a cheap field copy of the allocator's
        // accounting state (no heap walk), so this is safe to call from a
        // diagnostic path.
        let mut usage = crate::ffi::JSMemoryUsage::default();
        // SAFETY: `self.inner` owns a live JSRuntime for the duration of the
        // call, and `usage` is a valid out-pointer.
        unsafe {
            crate::ffi::JS_ComputeMemoryUsage(self.inner.raw_rt(), &mut usage);
        }
        Some(usage.malloc_size.max(0) as u64)
    }

    fn set_interrupt_handler(&self, handler: Box<dyn Fn() -> bool + Send + Sync>) {
        // Install the engine-agnostic handler on the QuickJS runtime. The
        // runtime's interrupt trampoline (attached once at creation) polls
        // it — together with any armed eval deadline — from the interpreter
        // loop, so runaway scripts can be stopped.
        self.inner
            .set_interrupt_handler(Some(Box::new(move || handler())));
    }
}

/// QuickJS context wrapper.
pub struct QuickJsContext {
    inner: Context,
}

// KYVELIX-W554A: implement the engine-agnostic context trait directly on the
// high-level `Context` too (workers own a `Context` and now install the async
// host bridge with a WaitSignal wake hook on it). Delegates to the inherent
// methods; identical semantics to the `QuickJsContext` wrapper.
impl JsContextHandle for Context {
    fn eval(&mut self, code: &str, filename: &str) -> Result<Box<dyn JsValueHandle>, JsError> {
        match Context::eval_value(self, code, filename) {
            Ok(v) => Ok(Box::new(QuickJsValueHandle { inner: v }) as Box<dyn JsValueHandle>),
            Err(e) => Err(convert_exception(e)),
        }
    }

    fn eval_and_run_jobs(&mut self, code: &str, filename: &str) -> Result<Box<dyn JsValueHandle>, JsError> {
        let result = Context::eval_value(self, code, filename);
        let _ = Context::run_jobs(self);
        match result {
            Ok(v) => Ok(Box::new(QuickJsValueHandle { inner: v }) as Box<dyn JsValueHandle>),
            Err(e) => Err(convert_exception(e)),
        }
    }

    fn eval_with_timeout(
        &mut self,
        code: &str,
        filename: &str,
        timeout: std::time::Duration,
    ) -> Result<Box<dyn JsValueHandle>, JsError> {
        match Context::eval_value_with_timeout(self, code, filename, timeout) {
            Ok(v) => Ok(Box::new(QuickJsValueHandle { inner: v }) as Box<dyn JsValueHandle>),
            Err(e) => Err(convert_exception(e)),
        }
    }

    fn eval_bytecode(
        &mut self,
        bytecode: &[u8],
        filename: &str,
    ) -> Result<Box<dyn JsValueHandle>, JsError> {
        match Context::eval_bytecode(self, bytecode, filename) {
            Ok(v) => Ok(Box::new(QuickJsValueHandle { inner: v }) as Box<dyn JsValueHandle>),
            Err(e) => Err(convert_exception(e)),
        }
    }

    fn run_jobs(&mut self) -> Result<usize, JsError> {
        Context::run_jobs(self).map_err(convert_exception)
    }

    fn gc(&mut self) {
        Context::gc(self);
    }

    fn register_fn(
        &mut self,
        name: &str,
        length: i32,
        f: Box<dyn Fn(&mut dyn JsContextHandle, &[Box<dyn JsValueHandle>]) -> Result<serde_json::Value, String> + Send + Sync + 'static>,
    ) -> Result<(), String> {
        self.register_fn_engine(name, length, std::sync::Arc::from(f))
    }

    fn register_fn_js(
        &mut self,
        name: &str,
        length: i32,
        f: Box<
            dyn Fn(&mut dyn JsContextHandle, &[Box<dyn JsValueHandle>]) -> Result<Box<dyn JsValueHandle>, String>
                + Send
                + Sync
                + 'static,
        >,
    ) -> Result<(), String> {
        self.register_fn_js_engine(name, length, std::sync::Arc::from(f))
    }

    fn global(&self) -> Box<dyn JsValueHandle> {
        Box::new(QuickJsValueHandle { inner: Context::global(self) })
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// SAFETY: QuickJS context is not thread-safe, but we only use it from a single thread per context.
// The JsContextHandle trait requires Send+Sync for the trait object, but we ensure single-threaded access.
unsafe impl Send for QuickJsContext {}
unsafe impl Sync for QuickJsContext {}

impl JsContextHandle for QuickJsContext {
    fn eval(&mut self, code: &str, filename: &str) -> Result<Box<dyn JsValueHandle>, JsError> {
        let result = self.inner.eval_value(code, filename);
        match result {
            Ok(v) => Ok(Box::new(QuickJsValueHandle { inner: v }) as Box<dyn JsValueHandle>),
            Err(e) => Err(convert_exception(e)),
        }
    }

    fn eval_and_run_jobs(&mut self, code: &str, filename: &str) -> Result<Box<dyn JsValueHandle>, JsError> {
        let result = self.inner.eval_value(code, filename);
        let _ = self.inner.run_jobs();
        match result {
            Ok(v) => Ok(Box::new(QuickJsValueHandle { inner: v }) as Box<dyn JsValueHandle>),
            Err(e) => Err(convert_exception(e)),
        }
    }

    fn eval_with_timeout(
        &mut self,
        code: &str,
        filename: &str,
        timeout: std::time::Duration,
    ) -> Result<Box<dyn JsValueHandle>, JsError> {
        // Real deadline: arms the runtime interrupt deadline for the eval
        // window only (disarmed before returning, so the job pump and
        // other contexts are unaffected). Exceeding `timeout` raises
        // `InternalError: interrupted` in JS, surfaced as a JsError.
        let result = self.inner.eval_value_with_timeout(code, filename, timeout);
        match result {
            Ok(v) => Ok(Box::new(QuickJsValueHandle { inner: v }) as Box<dyn JsValueHandle>),
            Err(e) => Err(convert_exception(e)),
        }
    }

    fn eval_bytecode(
        &mut self,
        bytecode: &[u8],
        filename: &str,
    ) -> Result<Box<dyn JsValueHandle>, JsError> {
        // KYVELIX-W62: the real bytecode path — `JS_ReadObject` rebuilds the
        // compiled function and `JS_EvalFunction` runs it with
        // `this = globalThis` (see `Context::eval_bytecode`). The blob must
        // come from this engine build; anything else fails closed with an
        // exception, and the caller can fall back to compiling the source.
        let result = self.inner.eval_bytecode(bytecode, filename);
        match result {
            Ok(v) => Ok(Box::new(QuickJsValueHandle { inner: v }) as Box<dyn JsValueHandle>),
            Err(e) => Err(convert_exception(e)),
        }
    }

    fn run_jobs(&mut self) -> Result<usize, JsError> {
        self.inner.run_jobs().map_err(convert_exception)
    }

    fn gc(&mut self) {
        // KYVELIX-W470A: adaptive skip for redundant post-commit collections.
        self.inner.gc_adaptive();
    }

    fn register_fn(
        &mut self,
        name: &str,
        length: i32,
        f: Box<dyn Fn(&mut dyn JsContextHandle, &[Box<dyn JsValueHandle>]) -> Result<serde_json::Value, String> + Send + Sync + 'static>,
    ) -> Result<(), String> {
        // KYVELIX-W470A: dedicated engine trampoline (no intermediate
        // Vec<JsValue> / double dup / extra facade).
        self.inner.register_fn_engine(name, length, std::sync::Arc::from(f))
    }

    fn register_fn_js(
        &mut self,
        name: &str,
        length: i32,
        f: Box<
            dyn Fn(&mut dyn JsContextHandle, &[Box<dyn JsValueHandle>]) -> Result<Box<dyn JsValueHandle>, String>
                + Send
                + Sync
                + 'static,
        >,
    ) -> Result<(), String> {
        // KYVELIX-W470A: dedicated engine trampoline (cross-realm handoff).
        self.inner.register_fn_js_engine(name, length, std::sync::Arc::from(f))
    }

    fn global(&self) -> Box<dyn JsValueHandle> {
        Box::new(QuickJsValueHandle { inner: self.inner.global() })
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl QuickJsContext {
    /// KYVELIX-W500A: evaluate and return a structured host-error envelope
    /// on failure (preserves thrown custom properties). Used by
    /// `jsrt::function::eval_script_host` for the cdp eval-script hook.
    pub fn eval_host_error(
        &self,
        code: &str,
        filename: &str,
    ) -> Result<Box<dyn JsValueHandle>, String> {
        match self.inner.eval_value_host_error(code, filename) {
            Ok(v) => Ok(Box::new(QuickJsValueHandle { inner: v }) as Box<dyn JsValueHandle>),
            Err(e) => Err(e.to_envelope()),
        }
    }

    /// KYVELIX-WKA55: sliced evaluation with a native plateau probe.
    pub fn eval_sliced(
        &self,
        code: &str,
        filename: &str,
        ceiling: Option<std::time::Duration>,
        control: &crate::slice::SliceControl,
    ) -> crate::slice::SliceOutcome<Box<dyn JsValueHandle>, JsError> {
        self.inner
            .eval_sliced(code, filename, ceiling, control)
            .map(|v| Box::new(QuickJsValueHandle { inner: v }) as Box<dyn JsValueHandle>)
            .map_err(convert_exception)
    }

    /// KYVELIX-WKA55: sliced microtask drain with a native plateau probe.
    pub fn run_jobs_sliced(
        &self,
        control: &crate::slice::SliceControl,
    ) -> Result<usize, JsError> {
        self.inner.run_jobs_sliced(control).map_err(convert_exception)
    }
}

/// QuickJS value handle wrapper.
#[derive(Clone)]
pub struct QuickJsValueHandle {
    inner: JsValue,
}

// SAFETY: JsValue contains raw pointers, but we only use it from a single thread per context.
// The JsValueHandle trait requires Send+Sync for the trait object, but we ensure single-threaded access.
unsafe impl Send for QuickJsValueHandle {}
unsafe impl Sync for QuickJsValueHandle {}

impl JsValueHandle for QuickJsValueHandle {
    fn to_json(&self) -> serde_json::Value {
        self.inner.to_json()
    }

    fn to_display_string(&self) -> String {
        self.inner.to_display_string()
    }

    fn type_tag(&self) -> &'static str {
        match self.inner.tag() {
            t if t == ffi::JS_TAG_UNDEFINED as i32 => "undefined",
            t if t == ffi::JS_TAG_NULL as i32 => "object", // null is "object" in CDP
            t if t == ffi::JS_TAG_BOOL as i32 => "boolean",
            t if t == ffi::JS_TAG_INT as i32 || t == ffi::JS_TAG_FLOAT64 as i32 => "number",
            t if t == ffi::JS_TAG_STRING as i32 => "string",
            t if t == ffi::JS_TAG_SYMBOL as i32 => "symbol",
            t if t == ffi::JS_TAG_BIG_INT as i32 || t == ffi::JS_TAG_SHORT_BIG_INT as i32 => "bigint",
            _ => {
                if self.inner.is_function() {
                    "function"
                } else {
                    "object"
                }
            }
        }
    }

    fn subtype(&self) -> Option<&'static str> {
        if self.inner.tag() == ffi::JS_TAG_NULL as i32 {
            return Some("null");
        }
        if self.inner.is_function() {
            return None;
        }
        let tag = self.inner.tag();
        if tag == ffi::JS_TAG_OBJECT as i32 {
            if unsafe { ffi::JS_IsArray(self.inner.raw()) } {
                Some("array")
            } else if unsafe { ffi::JS_IsError(self.inner.ctx(), self.inner.raw()) } {
                Some("error")
            } else if unsafe { ffi::JS_IsArrayBuffer(self.inner.raw()) } {
                Some("arraybuffer")
            } else {
                // Check for promise
                let then = unsafe { ffi::JS_GetPropertyStr(self.inner.ctx(), self.inner.raw(), c"then".as_ptr()) };
                let is_promise = ffi::js_value_get_tag(then) != ffi::JS_TAG_EXCEPTION as i32
                    && ffi::js_value_get_tag(then) == ffi::JS_TAG_OBJECT as i32
                    && unsafe { ffi::JS_IsFunction(self.inner.ctx(), then) };
                if is_promise {
                    unsafe { ffi::JS_FreeValue(self.inner.ctx(), then) };
                    Some("promise")
                } else {
                    if ffi::js_value_get_tag(then) == ffi::JS_TAG_EXCEPTION as i32 {
                        unsafe { let e = ffi::JS_GetException(self.inner.ctx()); ffi::JS_FreeValue(self.inner.ctx(), e); }
                    } else {
                        unsafe { ffi::JS_FreeValue(self.inner.ctx(), then) };
                    }
                    None
                }
            }
        } else {
            None
        }
    }

    fn to_remote_object(&self) -> RemoteObject {
        self.inner.to_remote_object()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl QuickJsValueHandle {
    /// KYVELIX-WKA55: wrap an owned `JsValue` (sliced-eval success path in
    /// `crate::slice::eval_sliced` when the concrete context is a bare
    /// `Context`).
    pub fn wrap(inner: JsValue) -> Self {
        Self { inner }
    }

    /// KYVELIX-W470A: wrap an owned raw value (host-fn trampoline args).
    pub(crate) fn from_raw(ctx: std::ptr::NonNull<ffi::JSContext>, raw: ffi::JSValue) -> Self {
        Self {
            inner: JsValue::from_raw(ctx, raw),
        }
    }

    /// KYVELIX-W470A: reference-counted clone of the native value.
    pub(crate) fn inner_clone(&self) -> JsValue {
        self.inner.clone()
    }

    /// Native QuickJS context pointer behind this handle.
    ///
    /// KYVELIX-REALMS-PHASE4: lets the prelude bytecode cache recover a
    /// native context through the engine-agnostic seam (`as_any`), without
    /// any engine type appearing in a cross-crate signature. The pointer is
    /// valid while the owning context is alive.
    pub fn raw_ctx(&self) -> *mut ffi::JSContext {
        self.inner.raw_ctx()
    }

    /// Native value behind this handle (borrowed — for FFI calls that do
    /// not consume it).
    ///
    /// KYVELIX-W93A: lets the wasm bridge register a JS function as a wasm
    /// import callback through the seam (`__kyvWasmRegFn`).
    pub fn raw_value(&self) -> ffi::JSValue {
        self.inner.raw()
    }

    /// Is this handle a callable JS function?
    pub fn is_function_value(&self) -> bool {
        self.inner.is_function()
    }
}

/// KYVELIX-W159A: classified eval entry points on the QuickJS backend.
///
/// These run the ordinary eval paths unchanged and only re-package the
/// error: the engine-agnostic [`JsError`] verbatim, plus its hard-failure
/// classification (`ErrorKind`, `None` for an ordinary JS exception).
/// That is the seam attachment the fallback decision
/// (`crate::fallback::FallbackRuntime`) consumes — without it a real
/// deadline / stack / OOM failure reaches the host as an opaque error
/// string and the `FallbackPolicy` never gets consulted.
///
/// The classification only ever sees errors that crossed the eval
/// boundary, so an in-page-caught `RangeError` (a page wrapping its own
/// recursion in `try`/`catch`) can never classify as a hard failure.
impl QuickJsContext {
    /// KYVELIX-W470A: borrowed facade over a raw context (host-fn trampoline).
    /// Caller must `std::mem::forget` the returned wrapper so its Drop never
    /// frees the borrowed context.
    pub(crate) unsafe fn borrow_raw(ctx: *mut ffi::JSContext) -> Self {
        let borrowed = Context::borrow_raw(ctx);
        Self {
            inner: std::mem::ManuallyDrop::into_inner(borrowed),
        }
    }

    /// Raw context pointer (borrowed).
    pub(crate) fn raw_ctx(&self) -> *mut ffi::JSContext {
        self.inner.raw()
    }

    /// [`JsContextHandle::eval`] with hard-failure classification.
    pub fn eval_classified(
        &mut self,
        code: &str,
        filename: &str,
    ) -> Result<Box<dyn JsValueHandle>, crate::classify::ClassifiedError> {
        self.inner
            .eval_value(code, filename)
            .map(|v| Box::new(QuickJsValueHandle { inner: v }) as Box<dyn JsValueHandle>)
            .map_err(|e| convert_exception(e).into())
    }

    /// [`JsContextHandle::eval_with_timeout`] with hard-failure
    /// classification — the deadline path, where a runaway script surfaces
    /// as `InternalError: interrupted`.
    pub fn eval_with_timeout_classified(
        &mut self,
        code: &str,
        filename: &str,
        timeout: std::time::Duration,
    ) -> Result<Box<dyn JsValueHandle>, crate::classify::ClassifiedError> {
        self.inner
            .eval_value_with_timeout(code, filename, timeout)
            .map(|v| Box::new(QuickJsValueHandle { inner: v }) as Box<dyn JsValueHandle>)
            .map_err(|e| convert_exception(e).into())
    }
}

/// QuickJS event loop implementation.
pub struct QuickJsEventLoop {
    timers: Mutex<HashMap<u64, (std::time::Instant, Box<dyn FnOnce() + Send + 'static>)>>,
    next_timer_id: Mutex<u64>,
    wake_tx: Option<tokio::sync::mpsc::UnboundedSender<()>>,
}

impl QuickJsEventLoop {
    pub fn new() -> Self {
        Self {
            timers: Mutex::new(HashMap::new()),
            next_timer_id: Mutex::new(1),
            wake_tx: None,
        }
    }

    pub fn with_wake(wake_tx: tokio::sync::mpsc::UnboundedSender<()>) -> Self {
        Self {
            timers: Mutex::new(HashMap::new()),
            next_timer_id: Mutex::new(1),
            wake_tx: Some(wake_tx),
        }
    }
}

impl JsEventLoop for QuickJsEventLoop {
    fn pump(&mut self) -> bool {
        // In QuickJS, the event loop is driven by the JS lane scheduler.
        // This is a no-op for the QuickJS backend since the scheduler
        // directly calls run_jobs and timer callbacks.
        false
    }

    fn schedule_timer(&mut self, delay: std::time::Duration, callback: Box<dyn FnOnce() + Send + 'static>) {
        let id = {
            let mut next = self.next_timer_id.lock().unwrap();
            let id = *next;
            *next = next.wrapping_add(1);
            id
        };
        let deadline = std::time::Instant::now() + delay;
        self.timers.lock().unwrap().insert(id, (deadline, callback));
        if let Some(tx) = &self.wake_tx {
            let _ = tx.send(());
        }
    }

    fn cancel_timer(&mut self, handle: TimerHandle) {
        self.timers.lock().unwrap().remove(&handle.0);
    }

    fn wake(&self) {
        if let Some(tx) = &self.wake_tx {
            let _ = tx.send(());
        }
    }
}

/// Default Web API registry for QuickJS.
pub struct QuickJsWebApiRegistry;

impl WebApiRegistry for QuickJsWebApiRegistry {
    fn register_all(&self, ctx: &mut dyn JsContextHandle) {
        // Register console API
        let _ = ctx.register_fn("__kyvelix_console_log", 2, Box::new(|_ctx, _args| {
            // Console logging is handled by the CDP dispatcher
            Ok(serde_json::json!(null))
        }));

        // Register timer_now
        let _ = ctx.register_fn("__kyvelix_timer_now", 0, Box::new(|_ctx, _args| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as f64;
            Ok(serde_json::json!(now))
        }));

        // Register timer pump
        let _ = ctx.register_fn("__kyvelix_pump_timers", 0, Box::new(|_ctx, _args| {
            Ok(serde_json::json!(null))
        }));
    }

    fn register(&self, ctx: &mut dyn JsContextHandle, api_name: &str) -> Result<(), String> {
        match api_name {
            "console" => {
                ctx.register_fn("__kyvelix_console_log", 2, Box::new(|_ctx, _args| {
                    Ok(serde_json::json!(null))
                }))?;
            }
            "timers" => {
                ctx.register_fn("__kyvelix_timer_now", 0, Box::new(|_ctx, _args| {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as f64;
                    Ok(serde_json::json!(now))
                }))?;
                ctx.register_fn("__kyvelix_pump_timers", 0, Box::new(|_ctx, _args| {
                    Ok(serde_json::json!(null))
                }))?;
            }
            _ => return Err(format!("Unknown API: {}", api_name)),
        }
        Ok(())
    }

    fn api_names(&self) -> Vec<&'static str> {
        vec!["console", "timers", "fetch", "dom", "crypto", "webcrypto"]
    }
}