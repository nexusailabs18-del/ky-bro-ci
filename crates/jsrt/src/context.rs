//! JS context — evaluation, exception capture, global object.

use std::cell::{Cell, RefCell};
use std::ffi::CString;
use std::ptr::NonNull;
use std::sync::Arc;

use crate::ffi;
use crate::protocol::RemoteObject;
use crate::runtime::{affinity_action, AffinityAction, AffinityGuard};
use crate::runtime::RuntimeInner;
use crate::snapshot::{InlineScriptBytecode, InlineScriptCache};
use crate::value::JsValue;

/// One stack frame parsed from a QuickJS exception stack trace.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct StackFrame {
    /// Function name, if the frame has one (`at fn (url:line:col)`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function_name: Option<String>,
    /// Script URL / filename.
    pub url: String,
    /// 1-based line number.
    pub line: u32,
    /// 1-based column number.
    pub column: u32,
}

/// Structured info about a thrown JS exception (or syntax error).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct ExceptionInfo {
    /// Error class name, e.g. "TypeError" (best effort; "Error" fallback).
    pub name: String,
    /// `error.message` (without the "Name: " prefix).
    pub message: String,
    /// Parsed stack frames (empty if the exception had no stack).
    pub stack: Vec<StackFrame>,
    /// Raw `.stack` string as produced by QuickJS (kept verbatim for CDP
    /// `exceptionDetails.stackTrace` assembly).
    pub raw_stack: String,
}

impl std::fmt::Display for ExceptionInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.name, self.message)
    }
}

impl std::error::Error for ExceptionInfo {}

/// Outcome of one `eval`. V8-shaped enough for `Runtime.evaluate`:
/// either a `RemoteObject`-ish result or structured exception details.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct EvalOutcome {
    pub result: Result<RemoteObject, ExceptionInfo>,
}

/// One QuickJS `JSContext`. Owns the context; created via `Runtime::new_context`.
///
/// Holds a shared handle to the runtime, so dropping `Runtime` first is safe.
pub struct Context {
    /// Shared runtime handle (keeps the engine runtime alive). `None` only
    /// for borrowed facades created inside native trampolines.
    inner: Option<Arc<RuntimeInner>>,
    /// KYVELIX-W140A: the thread this context was created on. Diagnostics
    /// only — sequential use from another thread stays legal (see
    /// [`Context::created_on_thread`]).
    creation_thread: std::thread::ThreadId,
    rt: NonNull<ffi::JSRuntime>,
    ctx: NonNull<ffi::JSContext>,
    /// KYVELIX-W272A: process-unique generation of this context, captured
    /// by every `JsValue` created from it. Debug-only: `JsValue::drop`
    /// asserts the generation is still alive before `JS_FreeValue`,
    /// turning the W269A use-after-free (drop glue into a freed QuickJS
    /// heap) into a deterministic panic. Absent in release builds (zero
    /// cost — see [`crate::liveness`]).
    #[cfg(debug_assertions)]
    gen: u64,
}

// SAFETY: Context contains raw pointers to QuickJS C structures. QuickJS
// contexts are not thread-safe, but we guarantee single-threaded access by
// guarding all Context operations with a Mutex in the CDP dispatcher.
// This impl allows Context to be stored in Arc<Mutex<Context>> for cross-thread
// storage while maintaining the single-threaded access invariant.
unsafe impl Send for Context {}
// KYVELIX-W554A: JsContextHandle requires Send + Sync; like QuickJsContext,
// actual access stays single-threaded (worker/world owns the context).
unsafe impl Sync for Context {}

impl Context {
    pub(crate) fn from_raw(inner: Arc<RuntimeInner>, ctx: NonNull<ffi::JSContext>) -> Self {
        let rt = ctx_runtime(ctx.as_ptr());
        Self {
            inner: Some(inner),
            creation_thread: std::thread::current().id(),
            rt,
            ctx,
            #[cfg(debug_assertions)]
            gen: crate::liveness::register(ctx.as_ptr()),
        }
    }

    /// Raw context pointer (borrowed). For internal/advanced use.
    pub(crate) fn raw(&self) -> *mut ffi::JSContext {
        self.ctx.as_ptr()
    }

    /// Raw runtime pointer (borrowed).
    pub(crate) fn raw_rt(&self) -> *mut ffi::JSRuntime {
        self.rt.as_ptr()
    }

    /// Borrow a raw `JSContext` as a `Context` facade (no Drop effect).
    /// Used by native trampolines.
    ///
    /// # Safety
    /// `ctx` must be a valid, live `JSContext` for the duration the facade
    /// is used. The returned facade is wrapped in `ManuallyDrop`; it must
    /// not be leaked into ownership paths that would free the context.
    pub(crate) unsafe fn borrow_raw(ctx: *mut ffi::JSContext) -> std::mem::ManuallyDrop<Self> {
        let rt = ctx_runtime(ctx);
        std::mem::ManuallyDrop::new(Self {
            inner: None,
            // Facades are created on the thread that already holds the
            // runtime (inside a native trampoline); the value is never read
            // for facades but keeps the struct uniform.
            creation_thread: std::thread::current().id(),
            rt,
            ctx: NonNull::new(ctx).expect("null JSContext"),
            #[cfg(debug_assertions)]
            // A facade views the owning context's generation. The field is
            // never read (facades never run `Drop`); it only keeps the
            // struct uniform.
            gen: crate::liveness::generation_of(ctx),
        })
    }

    /// KYVELIX-W82A: re-point the runtime's stack-overflow guard at the
    /// current thread before entering the engine (see
    /// `RuntimeInner::refresh_stack_top`). No-op when the guard was already
    /// refreshed on this thread.
    pub(crate) fn refresh_stack_top(&self) {
        if let Some(inner) = &self.inner {
            inner.refresh_stack_top();
        }
    }

    /// KYVELIX-W504A: diagnostic hook for the stack-guard refresh microbench
    /// (examples/w504a_bench.rs). Not part of the public engine surface.
    #[doc(hidden)]
    pub fn debug_refresh_stack_top(&self) {
        self.refresh_stack_top();
    }

    /// KYVELIX-W140A: the thread this context was created on — the audit
    /// trail for the thread-affinity guard (sequential use from another
    /// thread stays LEGAL: QuickJS only forbids concurrent use, and the
    /// host's tokio workers legitimately migrate a world between threads
    /// under its per-target mutex — the same reason W82A refreshes the
    /// stack guard per eval).
    #[must_use]
    pub fn created_on_thread(&self) -> std::thread::ThreadId {
        self.creation_thread
    }

    /// KYVELIX-W140A: enter the owning runtime's thread-affinity guard for
    /// one engine operation on an OWNED context.
    ///
    /// * free runtime → acquire the slot for this thread (released when the
    ///   returned guard drops — panic-safe, so a host-fn panic can never
    ///   leak the slot);
    /// * slot held by THIS thread → same-thread reentry (a host fn calling
    ///   back into the engine, or `Runtime::new_context`'s shim install):
    ///   allowed, bypassed guard;
    /// * slot held by ANOTHER thread → concurrent use of a non-thread-safe
    ///   runtime: `panic!` under the `Panic` action (debug default),
    ///   otherwise an `EngineError` `ExceptionInfo` (release default);
    /// * borrowed facade (`inner == None`, host-fn trampolines) → bypassed:
    ///   the thread that created the facade already holds the runtime.
    pub(crate) fn enter_affinity(&self) -> Result<AffinityGuard, ExceptionInfo> {
        let Some(inner) = &self.inner else {
            return Ok(AffinityGuard::bypassed());
        };
        let action = affinity_action();
        match inner.affinity.enter_affinity_with(action) {
            Ok(guard) => Ok(guard),
            Err(v) => match action {
                AffinityAction::Panic => panic!("{}", v.message()),
                _ => Err(v.into_exception()),
            },
        }
    }

    /// KYVELIX-W140A: same guard for entry points with no error channel
    /// (`gc`, `global`, `detach_array_buffer`): a violation panics under
    /// every action (there is no in-band way to report it, and proceeding
    /// would race the runtime). `KYVELIX_JS_AFFINITY=off` bypasses.
    pub(crate) fn enter_affinity_infallible(&self) -> AffinityGuard {
        match self.enter_affinity() {
            Ok(guard) => guard,
            Err(v) => panic!("{}", v.message),
        }
    }

    /// Evaluate `code` as a global script. Returns a V8-shaped outcome.
    pub fn eval(&mut self, code: &str, filename: &str) -> EvalOutcome {
        EvalOutcome {
            result: self.eval_value(code, filename).map(|v| v.to_remote_object()),
        }
    }

    /// Evaluate with an execution deadline (uses the runtime interrupt
    /// handler). Exceeding `timeout` interrupts with
    /// `InternalError: interrupted`, reported as an `ExceptionInfo`.
    ///
    /// The deadline covers only this eval window: it is disarmed (restoring
    /// any outer deadline) before returning, so `run_jobs` and other
    /// contexts' work are never affected by it.
    pub fn eval_with_timeout(
        &mut self,
        code: &str,
        filename: &str,
        timeout: std::time::Duration,
    ) -> EvalOutcome {
        EvalOutcome {
            result: self
                .eval_value_with_timeout(code, filename, timeout)
                .map(|v| v.to_remote_object()),
        }
    }

    /// Evaluate with an execution deadline, returning the raw value
    /// (for jobs, host calls, DOM bindings).
    ///
    /// The deadline is armed via a nesting- and panic-safe guard: a
    /// reentrant `eval_with_timeout` on an owning context restores the
    /// outer deadline, and a host-fn panic can never leak the deadline
    /// into later evals or the job pump. Borrowed facades (host-fn
    /// trampolines) have no runtime handle and fall back to a plain
    /// eval — they remain bounded by whatever runtime-global deadline
    /// the surrounding eval armed (the deadline covers the whole dynamic
    /// extent of the eval call).
    pub fn eval_value_with_timeout(
        &mut self,
        code: &str,
        filename: &str,
        timeout: std::time::Duration,
    ) -> Result<JsValue, ExceptionInfo> {
        let Some(inner) = self.inner.clone() else {
            // Borrowed facades (host-fn trampolines): no interrupt support.
            return self.eval_value(code, filename);
        };
        let _guard = inner.arm_deadline(timeout);
        self.eval_value(code, filename)
    }

    /// KYVELIX-WKA55: sliced evaluation with a native plateau probe.
    ///
    /// Runs `code` under a ≤`control.slice()`-ms probe cadence with a hard
    /// `ceiling` (in addition to the W716A script budget, which is never
    /// loosened). The probe is polled from the runtime interrupt handler while
    /// the engine is suspended, so it must not run page JS. See [`crate::slice`]
    /// for the contract. KYVELIX-WKA108: the cadence is lane-scoped (the first
    /// sliced unit of a navigation starts the clock; the ceiling is armed
    /// "at most" so it can never replace a stricter navigation deadline).
    ///
    /// KYVELIX-WKA64: this works on a **borrowed host-fn facade** too. cdp
    /// reaches the engine for page bundles through the `__kyvelix_eval_script`
    /// host fn, whose `&mut dyn JsContextHandle` is a facade with
    /// `inner == None`; the facade has no `Arc<RuntimeInner>` of its own, so it
    /// resolves the runtime it actually runs on through the weak registry and
    /// arms the probe there — the same handler the trampoline polls. Before
    /// WKA64 this branch silently ran an unsliced eval, which is why the probe
    /// never fired on the cdp path (`plateau_probes == 0`).
    pub fn eval_sliced(
        &self,
        code: &str,
        filename: &str,
        ceiling: Option<std::time::Duration>,
        control: &crate::slice::SliceControl,
    ) -> crate::slice::SliceOutcome<JsValue, ExceptionInfo> {
        use crate::slice::{SliceOutcome, SliceVerdict};
        // KYVELIX-WKA64: an owned context carries its runtime; a borrowed
        // host-fn facade (`inner == None`) resolves it through the registry
        // (keyed by the raw `JSRuntime` the facade is running on).
        let inner = self
            .inner
            .clone()
            .or_else(|| crate::runtime::runtime_inner_for(self.rt.as_ptr()));
        let Some(inner) = inner else {
            // Genuinely detached facade (its owning runtime is gone): no
            // interrupt channel exists — plain eval, documented fallback.
            return match self.eval_value_ref(code, filename) {
                Ok(v) => SliceOutcome::Completed(v),
                Err(e) => SliceOutcome::Exception(e),
            };
        };
        // The probe is installed for the OUTERMOST sliced eval on this runtime
        // only (QuickJS polls one handler per runtime — see
        // `RuntimeInner::arm_slice`); the guard restores the caller's handler
        // and the previous deadline on drop.
        let arm = inner.arm_slice(control, ceiling);
        let r = self.eval_value_ref(code, filename);
        drop(arm);
        match control.verdict() {
            Some(SliceVerdict::Plateau) => SliceOutcome::PlateauStopped,
            Some(SliceVerdict::Deadline) => SliceOutcome::DeadlineStopped,
            _ => match r {
                Ok(v) => SliceOutcome::Completed(v),
                Err(e) => {
                    // A cut with no probe verdict is the hard ceiling firing.
                    if e.name == "InternalError" && e.message == "interrupted" {
                        SliceOutcome::DeadlineStopped
                    } else {
                        SliceOutcome::Exception(e)
                    }
                }
            },
        }
    }

    /// KYVELIX-W716A: arm the watchdog budget for a page-driven engine call
    /// (script eval or microtask drain) without extending a stricter deadline
    /// an outer caller already armed.
    ///
    /// Returns `None` for borrowed facades (host-fn trampolines carry no
    /// runtime handle) — those remain bounded by whatever runtime-global
    /// deadline the surrounding engine call armed.
    ///
    /// The `bool` is `true` when an OUTER deadline was already armed (so an
    /// `InternalError: interrupted` may belong to that caller, not to this
    /// watchdog) — the eval funnel uses it to keep its one-shot diagnostic
    /// honest.
    pub(crate) fn arm_watchdog_budget(
        &self,
        budget: std::time::Duration,
    ) -> Option<(crate::runtime::DeadlineGuard<'_>, bool)> {
        self.inner.as_ref().map(|inner| {
            let outer_armed = inner.deadline_armed();
            (inner.arm_deadline_at_most(budget), outer_armed)
        })
    }

    /// Evaluate and keep the raw value (for jobs, host calls, DOM bindings).
    ///
    /// KYVELIX-W140A: the funnel for every eval path (`eval`,
    /// `eval_with_timeout`, `eval_value_with_timeout` all land here), so the
    /// thread-affinity guard is entered exactly once per engine call.
    pub fn eval_value(&mut self, code: &str, filename: &str) -> Result<JsValue, ExceptionInfo> {
        self.eval_value_ref(code, filename)
    }

    /// KYVELIX-W488A: `&self` form of [`Self::eval_value`], used by the
    /// `run_jobs` async-host-call pump (which holds `&self`).
    pub(crate) fn eval_value_ref(&self, code: &str, filename: &str) -> Result<JsValue, ExceptionInfo> {
        let t_entry = crate::profile::start();
        // KYVELIX-W140A: one thread inside the runtime at a time.
        let _affinity = self.enter_affinity()?;
        // KYVELIX-W82A: guard must track THIS thread's stack (engine evals run
        // on tokio workers, not the runtime-creating thread).
        self.refresh_stack_top();
        // KYVELIX-W716A: script watchdog (see `jobs::DEFAULT_SCRIPT_BUDGET_MS`).
        // Armed at the funnel so every eval path — page scripts, nested
        // `__kyvelix_eval_script` re-entries, host-fn evals — is bounded, and
        // armed "at most" so an explicit `eval_with_timeout` / test262 deadline
        // is never loosened. Nested evals inherit the outer (earlier) deadline.
        let watchdog = crate::jobs::script_budget().and_then(|b| self.arm_watchdog_budget(b));
        let outer_deadline_armed = watchdog.as_ref().map_or(true, |(_, outer)| *outer);
        let _budget = watchdog.map(|(guard, _)| guard);
        crate::profile::add(&crate::profile::EVAL_ENTRY_NS, t_entry);
        let mut fbuf = [0u8; 128];
        let (c_file_ptr, _c_file_guard) = c_filename(filename, &mut fbuf);
        crate::profile::inc(&crate::profile::EVAL_CALLS);
        crate::profile::add_n(&crate::profile::EVAL_BYTES, code.len() as u64);
        let t_eval = crate::profile::start();
        let v = self.eval_value_inner(code, filename, c_file_ptr);
        crate::profile::add(&crate::profile::EVAL_NS, t_eval);
        if let Some(t) = t_eval {
            crate::profile::eval_record(filename, t.elapsed().as_nanos() as u64, code.len() as u64);
        }
        // KYVELIX-W716A: a watchdog cut is the expected fail-open path (the
        // page script dies, the document keeps loading) — say so once.
        if !outer_deadline_armed {
            if let Err(e) = &v {
                if e.name == "InternalError" && e.message == "interrupted" {
                    crate::jobs::note_script_budget_hit(filename, code.len());
                }
            }
        }
        v.map(|raw| JsValue::from_raw(self.ctx, raw))
    }

    /// KYVELIX-W495A: eval body with the per-runtime large-source bytecode
    /// cache (source-preserving, filename-keyed) and a stack buffer for
    /// small scripts. Semantics match a direct `JS_Eval` (including the
    /// top-level `error_back_trace` reset, replicated via an empty eval on
    /// the compile-only / cached paths).
    fn eval_value_inner(
        &self,
        code: &str,
        filename: &str,
        c_file_ptr: *const std::os::raw::c_char,
    ) -> Result<ffi::JSValue, ExceptionInfo> {
        let ctx = self.ctx.as_ptr();
        if code.len() >= 8192 && crate::snapshot::eval_cache_enabled() {
            // Borrowed host-fn facades have no Arc; resolve the owning
            // runtime's cache through the weak runtime registry (large
            // nested evals only, e.g. page bundles via __kyvelix_eval_script).
            let fallback;
            let cache_opt: Option<&crate::snapshot::EvalScriptCache> = match &self.inner {
                Some(i) => Some(i.eval_script_cache.as_ref()),
                None => {
                    fallback = crate::runtime::runtime_cache_for(self.rt.as_ptr());
                    fallback.as_deref()
                }
            };
            if let Some(cache) = cache_opt {
                // KYVELIX-W504A: hash the source ONCE per eval and reuse the
                // key for lookup / note_seen / insert (was 3 full FNV passes).
                let key = crate::snapshot::EvalScriptCache::key(code, filename);
                if let Some(hit) = cache.lookup_key(&key, code, filename) {
                    crate::profile::inc(&crate::profile::EVAL_CACHE_HITS);
                    let cleared = unsafe {
                        ffi::JS_Eval(ctx, b"\0".as_ptr().cast(), 0, c_file_ptr, ffi::JS_EVAL_TYPE_GLOBAL)
                    };
                    unsafe { ffi::JS_FreeValue(ctx, cleared) };
                    let _gc_guard = crate::gc::raise_for_install(self.rt.as_ptr());
                    let obj = unsafe {
                        ffi::JS_ReadObject(
                            ctx,
                            hit.bytes.as_ptr(),
                            hit.bytes.len(),
                            ffi::JS_READ_OBJ_BYTECODE,
                        )
                    };
                    if ffi::js_value_get_tag(obj) == ffi::JS_TAG_EXCEPTION as i32 {
                        let _ = self.take_exception();
                    } else if ffi::js_value_get_tag(obj) != ffi::JS_TAG_FUNCTION_BYTECODE as i32 {
                        unsafe { ffi::JS_FreeValue(ctx, obj) };
                    } else {
                        let ret = unsafe { ffi::JS_EvalFunction(ctx, obj) };
                        if ffi::js_value_get_tag(ret) == ffi::JS_TAG_EXCEPTION as i32 {
                            return Err(self.take_exception());
                        }
                        return Ok(ret);
                    }
                } else if cache.note_seen_key(key) {
                    crate::profile::inc(&crate::profile::EVAL_CACHE_MISSES);
                    let cleared = unsafe {
                        ffi::JS_Eval(ctx, b"\0".as_ptr().cast(), 0, c_file_ptr, ffi::JS_EVAL_TYPE_GLOBAL)
                    };
                    unsafe { ffi::JS_FreeValue(ctx, cleared) };
                    let mut c_code = Vec::with_capacity(code.len() + 1);
                    c_code.extend_from_slice(code.as_bytes());
                    c_code.push(0);
                    let fun = unsafe {
                        ffi::JS_Eval(
                            ctx,
                            c_code.as_ptr().cast(),
                            code.len(),
                            c_file_ptr,
                            ffi::JS_EVAL_TYPE_GLOBAL | ffi::JS_EVAL_FLAG_COMPILE_ONLY,
                        )
                    };
                    if ffi::js_value_get_tag(fun) == ffi::JS_TAG_EXCEPTION as i32 {
                        return Err(self.take_exception());
                    }
                    if ffi::js_value_get_tag(fun) != ffi::JS_TAG_FUNCTION_BYTECODE as i32 {
                        unsafe { ffi::JS_FreeValue(ctx, fun) };
                    } else {
                        let mut size: usize = 0;
                        let buf = unsafe {
                            ffi::JS_WriteObject(ctx, &mut size, fun, ffi::JS_WRITE_OBJ_BYTECODE)
                        };
                        if !buf.is_null() && size > 0 {
                            let bytes = unsafe { std::slice::from_raw_parts(buf, size) }.to_vec();
                            unsafe { ffi::js_free(ctx, buf.cast()) };
                            cache.insert_key(key, filename, bytes);
                        } else if !buf.is_null() {
                            unsafe { ffi::js_free(ctx, buf.cast()) };
                        }
                        let _gc_guard = crate::gc::raise_for_install(self.rt.as_ptr());
                        let ret = unsafe { ffi::JS_EvalFunction(ctx, fun) };
                        if ffi::js_value_get_tag(ret) == ffi::JS_TAG_EXCEPTION as i32 {
                            return Err(self.take_exception());
                        }
                        return Ok(ret);
                    }
                }
            }
        }
        // JS_Eval requires NUL-terminated input; small scripts use a stack
        // buffer (no heap alloc per eval).
        let mut stack_buf = [0u8; 256];
        let mut heap_buf: Vec<u8> = Vec::new();
        let ptr = if code.len() < stack_buf.len() {
            stack_buf[..code.len()].copy_from_slice(code.as_bytes());
            stack_buf[code.len()] = 0;
            stack_buf.as_ptr()
        } else {
            heap_buf.reserve(code.len() + 1);
            heap_buf.extend_from_slice(code.as_bytes());
            heap_buf.push(0);
            heap_buf.as_ptr()
        };
        let v = unsafe {
            ffi::JS_Eval(
                ctx,
                ptr.cast(),
                code.len(),
                c_file_ptr,
                ffi::JS_EVAL_TYPE_GLOBAL,
            )
        };
        if ffi::js_value_get_tag(v) == ffi::JS_TAG_EXCEPTION as i32 {
            Err(self.take_exception())
        } else {
            Ok(v)
        }
    }

    /// Evaluate `code` using the per-runtime inline script bytecode cache.
    ///
    /// KYVELIX-W373A: if `code` has been compiled before on this runtime,
    /// reuse the cached bytecode via `eval_bytecode` (deserialize + execute),
    /// skipping the parse+compile pass (~93% of the cost). On a miss, compile
    /// with `JS_EVAL_FLAG_COMPILE_ONLY`, serialize, cache, then execute.
    ///
    /// The `filename` is used only for stack traces on the compile path; the
    /// cached bytecode bakes in a synthetic "inline.js" name (the cache key
    /// is the source hash only). This is acceptable because inline scripts
    /// rarely have meaningful filenames in stack traces — the URL is the
    /// page URL, not a script file.
    pub fn eval_value_cached(&mut self, code: &str, filename: &str) -> Result<JsValue, ExceptionInfo> {
        crate::profile::inc(&crate::profile::EVAL_CACHED_CALLS);
        let t = crate::profile::start();
        let r = self.eval_value_cached_inner(code, filename);
        crate::profile::add(&crate::profile::EVAL_CACHED_NS, t);
        r
    }

    fn eval_value_cached_inner(&mut self, code: &str, filename: &str) -> Result<JsValue, ExceptionInfo> {
        // KYVELIX-W140A: one thread inside the runtime at a time.
        let _affinity = self.enter_affinity()?;
        // KYVELIX-W82A: guard must track THIS thread's stack.
        self.refresh_stack_top();

        // Fast path: check cache first (no affinity needed for the lookup).
        let cache = self.inner.as_ref().map(|inner| &inner.inline_script_cache);
        if let Some(cache) = cache {
            if let Some(hit) = cache.lookup(code) {
                // Cache hit: deserialize and execute bytecode.
                // KYVELIX-W72A: raise the GC threshold for the install.
                let _gc_guard = crate::gc::raise_for_install(self.rt.as_ptr());
                let obj = unsafe {
                    ffi::JS_ReadObject(
                        self.ctx.as_ptr(),
                        hit.as_bytes().as_ptr(),
                        hit.as_bytes().len(),
                        ffi::JS_READ_OBJ_BYTECODE,
                    )
                };
                if ffi::js_value_get_tag(obj) == ffi::JS_TAG_EXCEPTION as i32 {
                    return Err(self.take_exception());
                }
                let tag = ffi::js_value_get_tag(obj);
                if tag != ffi::JS_TAG_FUNCTION_BYTECODE as i32 {
                    unsafe { ffi::JS_FreeValue(self.ctx.as_ptr(), obj) };
                    return Err(engine_error(format!(
                        "{}: cached bytecode object is not a compiled function (tag {})",
                        filename, tag
                    )));
                }
                let ret = unsafe { ffi::JS_EvalFunction(self.ctx.as_ptr(), obj) };
                if ffi::js_value_get_tag(ret) == ffi::JS_TAG_EXCEPTION as i32 {
                    return Err(self.take_exception());
                }
                return Ok(JsValue::from_raw(self.ctx, ret));
            }
        }

        // Cache miss: compile with COMPILE_ONLY, serialize, cache, then execute.
        let mut c_code = Vec::with_capacity(code.len() + 1);
        c_code.extend_from_slice(code.as_bytes());
        c_code.push(0);
        let mut fbuf = [0u8; 128];
        let (c_file_ptr, _c_file_guard) = c_filename(filename, &mut fbuf);
        let fun = unsafe {
            ffi::JS_Eval(
                self.ctx.as_ptr(),
                c_code.as_ptr().cast(),
                code.len(),
                c_file_ptr,
                ffi::JS_EVAL_TYPE_GLOBAL | ffi::JS_EVAL_FLAG_COMPILE_ONLY,
            )
        };
        if ffi::js_value_get_tag(fun) == ffi::JS_TAG_EXCEPTION as i32 {
            return Err(self.take_exception());
        }
        let tag = ffi::js_value_get_tag(fun);
        if tag != ffi::JS_TAG_FUNCTION_BYTECODE as i32 {
            unsafe { ffi::JS_FreeValue(self.ctx.as_ptr(), fun) };
            return Err(engine_error(format!(
                "compiled object is not bytecode (tag {})",
                tag
            )));
        }
        let mut size: usize = 0;
        let buf = unsafe {
            ffi::JS_WriteObject(self.ctx.as_ptr(), &mut size, fun, crate::snapshot::effective_write_flags())
        };
        unsafe { ffi::JS_FreeValue(self.ctx.as_ptr(), fun) };
        if buf.is_null() || size == 0 {
            return Err(engine_error("JS_WriteObject returned no bytecode".to_string()));
        }
        let bytes = unsafe { std::slice::from_raw_parts(buf, size) }.to_vec();
        unsafe { ffi::js_free(self.ctx.as_ptr(), buf.cast()) };

        // Store in cache (share the same Arc for execution — no byte copy).
        let script = Arc::new(InlineScriptBytecode {
            key: crate::snapshot::InlineScriptKey::of(code),
            bytes,
            filename: "inline.js".to_string(),
        });
        if let Some(cache) = cache {
            cache.insert(Arc::clone(&script));
        }

        // Execute the bytecode we just compiled.
        let bytes = script.as_bytes();
        let _gc_guard = crate::gc::raise_for_install(self.rt.as_ptr());
        let obj = unsafe {
            ffi::JS_ReadObject(
                self.ctx.as_ptr(),
                bytes.as_ptr(),
                bytes.len(),
                ffi::JS_READ_OBJ_BYTECODE,
            )
        };
        if ffi::js_value_get_tag(obj) == ffi::JS_TAG_EXCEPTION as i32 {
            return Err(self.take_exception());
        }
        let tag = ffi::js_value_get_tag(obj);
        if tag != ffi::JS_TAG_FUNCTION_BYTECODE as i32 {
            unsafe { ffi::JS_FreeValue(self.ctx.as_ptr(), obj) };
            return Err(engine_error(format!(
                "{}: freshly compiled bytecode object is not a compiled function (tag {})",
                filename, tag
            )));
        }
        let ret = unsafe { ffi::JS_EvalFunction(self.ctx.as_ptr(), obj) };
        if ffi::js_value_get_tag(ret) == ffi::JS_TAG_EXCEPTION as i32 {
            return Err(self.take_exception());
        }
        Ok(JsValue::from_raw(self.ctx, ret))
    }

    /// Evaluate `code` as a global script, leaving any thrown exception
    /// **pending** on the context instead of snapshotting it.
    ///
    /// Used by host functions that must surface script errors verbatim
    /// (e.g. Test262 `$262.evalScript`, where a `SyntaxError` from global
    /// declaration instantiation must reach the test as a `SyntaxError`,
    /// not a host `InternalError`). On `Err(())` the caller is expected to
    /// propagate the pending exception to JS (see `register_fn_js`).
    pub fn eval_value_or_pending(&mut self, code: &str, filename: &str) -> Result<JsValue, ()> {
        // KYVELIX-W140A: same guard as `eval_value`. This entry point has no
        // in-band error channel (the caller propagates a pending JS
        // exception), so a violation under the `Error` action is logged and
        // reported as a generic failure; the `Panic` action panics inside
        // `enter_affinity`. The guard is bound so it is held for the whole
        // eval, not just the entry check.
        let _affinity = match self.enter_affinity() {
            Ok(guard) => guard,
            Err(v) => {
                tracing::error!("{}", v.message);
                return Err(());
            }
        };
        self.refresh_stack_top();
        let mut c_code = Vec::with_capacity(code.len() + 1);
        c_code.extend_from_slice(code.as_bytes());
        c_code.push(0);
        let mut fbuf = [0u8; 128];
        let (c_file_ptr, _c_file_guard) = c_filename(filename, &mut fbuf);
        let v = unsafe {
            ffi::JS_Eval(
                self.ctx.as_ptr(),
                c_code.as_ptr().cast(),
                code.len(),
                c_file_ptr,
                ffi::JS_EVAL_TYPE_GLOBAL,
            )
        };
        if ffi::js_value_get_tag(v) == ffi::JS_TAG_EXCEPTION as i32 {
            // JS_GetException clears the pending slot; JS_Throw restores it
            // (and takes ownership of the exception value).
            unsafe {
                let exc = ffi::JS_GetException(self.ctx.as_ptr());
                ffi::JS_Throw(self.ctx.as_ptr(), exc);
            }
            Err(())
        } else {
            Ok(JsValue::from_raw(self.ctx, v))
        }
    }

    /// Run the QuickJS garbage collector (Test262 `$262.gc()` host hook).
    ///
    /// KYVELIX-W140A: `JS_RunGC` walks and mutates the whole runtime heap —
    /// guarded like any other engine entry (infallible: a violation panics).
    pub fn gc(&self) {
        let _affinity = self.enter_affinity_infallible();
        self.run_gc_now();
    }

    /// KYVELIX-W470A: engine-trait `gc()` path (cdp post-commit collection).
    /// Skips redundant explicit collections when the previous one freed
    /// < 0.5% of the heap (bounded by heap growth < 50% since the last
    /// collection; QuickJS's threshold-driven collector still bounds the
    /// heap to 1.5x live). Public `Context::gc()` always collects.
    pub(crate) fn gc_adaptive(&self) {
        let _affinity = self.enter_affinity_infallible();
        let Some(inner) = &self.inner else {
            self.run_gc_now();
            return;
        };
        if !crate::gc::adaptive_enabled() {
            self.run_gc_now();
            return;
        }
        // KYVELIX-W495A: skip path does NO heap walk. `JS_ComputeMemoryUsage`
        // walks every GC object/shape (measured 12.8 ms on a 40 MB heap), so
        // the old growth check on every skip cost more than the collection.
        let budget = inner.gc_skip_budget.load(std::sync::atomic::Ordering::Relaxed);
        if budget > 0 {
            inner
                .gc_skip_budget
                .store(budget - 1, std::sync::atomic::Ordering::Relaxed);
            crate::profile::inc(&crate::profile::GC_SKIPS);
            return;
        }
        self.run_gc_now();
        let after = self.heap_malloc_size();
        let last = inner.last_gc_heap.load(std::sync::atomic::Ordering::Relaxed);
        inner
            .last_gc_heap
            .store(after, std::sync::atomic::Ordering::Relaxed);
        // Net reduction since the previous explicit collection. If the heap
        // did not shrink by >= 1% (or 64 KB), the collection was useless:
        // QuickJS's threshold collector already bounds the heap to 1.5x live.
        let freed = last.saturating_sub(after);
        let small = after > 4 * 1024 * 1024 && freed < (after / 100).max(64 * 1024);
        if small {
            let streak = inner
                .gc_useless_streak
                .load(std::sync::atomic::Ordering::Relaxed)
                .saturating_add(1);
            inner
                .gc_useless_streak
                .store(streak, std::sync::atomic::Ordering::Relaxed);
            let next = (3u32 << streak.min(4)).min(48);
            inner
                .gc_skip_budget
                .store(next, std::sync::atomic::Ordering::Relaxed);
        } else {
            inner
                .gc_useless_streak
                .store(0, std::sync::atomic::Ordering::Relaxed);
            inner
                .gc_skip_budget
                .store(0, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn heap_malloc_size(&self) -> u64 {
        let mut u = ffi::JSMemoryUsage::default();
        unsafe { ffi::JS_ComputeMemoryUsage(self.raw_rt(), &mut u) };
        u.malloc_size.max(0) as u64
    }

    fn run_gc_now(&self) {
        crate::profile::inc(&crate::profile::GC_CALLS);
        let prof = crate::profile::enabled();
        if prof {
            let mut u = ffi::JSMemoryUsage::default();
            unsafe { ffi::JS_ComputeMemoryUsage(self.raw_rt(), &mut u) };
            crate::profile::add_n(&crate::profile::GC_BEFORE_BYTES, u.malloc_size.max(0) as u64);
        }
        let t = crate::profile::start();
        unsafe { JS_RunGC(self.raw_rt()) }
        crate::profile::add(&crate::profile::GC_NS, t);
        if prof {
            let mut u = ffi::JSMemoryUsage::default();
            unsafe { ffi::JS_ComputeMemoryUsage(self.raw_rt(), &mut u) };
            crate::profile::add_n(&crate::profile::GC_AFTER_BYTES, u.malloc_size.max(0) as u64);
        }
    }

    /// Evaluate PRE-COMPILED QuickJS bytecode (qjsc-style) as a global
    /// script — the fast path for scripts compiled ahead of time (see
    /// [`Context::compile_bytecode`] and the `qjsc-lite` bin).
    ///
    /// `JS_ReadObject` rebuilds the bytecode function and `JS_EvalFunction`
    /// runs it with `this = globalThis`, i.e. exactly what evaluating the
    /// original source would have done, minus the parse+compile pass. The
    /// filename baked into the blob at compile time is what surfaces in
    /// stack traces; `filename` labels engine-level failures (a blob that
    /// is not a compiled function, a truncated or foreign blob).
    ///
    /// QuickJS bytecode is NOT a safe input format — only feed it blobs
    /// produced by this engine build (see `snapshot.rs` for the checksum
    /// discipline the on-disk cache applies).
    pub fn eval_bytecode(&mut self, bytecode: &[u8], filename: &str) -> Result<JsValue, ExceptionInfo> {
        // KYVELIX-W140A: deserializing + running bytecode mutates the
        // runtime (atom table, heap) — enter the thread-affinity guard.
        let _affinity = self.enter_affinity()?;
        self.refresh_stack_top();
        // KYVELIX-W72A: raise the GC threshold for the install — mid-install
        // collections mark a growing live set and free nothing (measured
        // ~4 ms of the dom-prelude install at the 1 MiB default). The guard
        // restores the previous threshold on every exit path.
        let _gc_guard = crate::gc::raise_for_install(self.rt.as_ptr());
        // SAFETY: `bytecode` is a borrowed slice; `ctx` is the live native
        // context.
        let obj = unsafe {
            ffi::JS_ReadObject(
                self.ctx.as_ptr(),
                bytecode.as_ptr(),
                bytecode.len(),
                ffi::JS_READ_OBJ_BYTECODE,
            )
        };
        if ffi::js_value_get_tag(obj) == ffi::JS_TAG_EXCEPTION as i32 {
            return Err(self.take_exception());
        }
        let tag = ffi::js_value_get_tag(obj);
        if tag != ffi::JS_TAG_FUNCTION_BYTECODE as i32 {
            unsafe { ffi::JS_FreeValue(self.ctx.as_ptr(), obj) };
            return Err(engine_error(format!(
                "{filename}: bytecode object is not a compiled function (tag {tag})"
            )));
        }
        // SAFETY: `obj` is a bytecode function owned by this context;
        // `JS_EvalFunction` consumes it.
        let ret = unsafe { ffi::JS_EvalFunction(self.ctx.as_ptr(), obj) };
        if ffi::js_value_get_tag(ret) == ffi::JS_TAG_EXCEPTION as i32 {
            return Err(self.take_exception());
        }
        Ok(JsValue::from_raw(self.ctx, ret))
    }

    /// Compile `source` to QuickJS bytecode — the qjsc half of the pair:
    /// `JS_Eval` with `JS_EVAL_FLAG_COMPILE_ONLY`, serialized with
    /// `JS_WriteObject`. Feed the result to [`Context::eval_bytecode`]
    /// (or emit it as a Rust static with the `qjsc-lite` bin).
    pub fn compile_bytecode(&mut self, source: &str, filename: &str) -> Result<Vec<u8>, ExceptionInfo> {
        // KYVELIX-W140A: the parser recurses and allocates on the runtime —
        // enter the thread-affinity guard.
        let _affinity = self.enter_affinity()?;
        // KYVELIX-W82A: the parser itself recurses on nested expressions, so
        // compiling deep source needs the guard on this thread too.
        self.refresh_stack_top();
        if source.is_empty() {
            return Err(engine_error("cannot compile empty source".to_string()));
        }
        let mut c_code = Vec::with_capacity(source.len() + 1);
        c_code.extend_from_slice(source.as_bytes());
        c_code.push(0);
        let mut fbuf = [0u8; 128];
        let (c_file_ptr, _c_file_guard) = c_filename(filename, &mut fbuf);
        // SAFETY: `c_code` is NUL-terminated and the filename outlives the call.
        let fun = unsafe {
            ffi::JS_Eval(
                self.ctx.as_ptr(),
                c_code.as_ptr().cast(),
                source.len(),
                c_file_ptr,
                ffi::JS_EVAL_TYPE_GLOBAL | ffi::JS_EVAL_FLAG_COMPILE_ONLY,
            )
        };
        if ffi::js_value_get_tag(fun) == ffi::JS_TAG_EXCEPTION as i32 {
            return Err(self.take_exception());
        }
        let tag = ffi::js_value_get_tag(fun);
        if tag != ffi::JS_TAG_FUNCTION_BYTECODE as i32 {
            unsafe { ffi::JS_FreeValue(self.ctx.as_ptr(), fun) };
            return Err(engine_error(format!(
                "compiled object is not bytecode (tag {tag})"
            )));
        }
        let mut size: usize = 0;
        // SAFETY: `fun` is a live bytecode function owned by this context.
        let buf = unsafe {
            ffi::JS_WriteObject(self.ctx.as_ptr(), &mut size, fun, ffi::JS_WRITE_OBJ_BYTECODE)
        };
        unsafe { ffi::JS_FreeValue(self.ctx.as_ptr(), fun) };
        if buf.is_null() || size == 0 {
            return Err(engine_error(
                "JS_WriteObject returned no bytecode".to_string(),
            ));
        }
        // SAFETY: `JS_WriteObject` returned `size` bytes allocated through
        // the runtime allocator; copy them out before freeing.
        let bytes = unsafe { std::slice::from_raw_parts(buf, size) }.to_vec();
        // SAFETY: `buf` came from `JS_WriteObject` and is freed exactly once
        // here, through the matching runtime allocator entry point.
        unsafe { ffi::js_free(self.ctx.as_ptr(), buf.cast()) };
        Ok(bytes)
    }

    /// Detach an ArrayBuffer (Test262 `$262.detachArrayBuffer` host hook).
    /// No-op if the value is not an ArrayBuffer.
    ///
    /// KYVELIX-W140A: mutates the object (and the runtime's buffer list) —
    /// guarded (infallible entry: a violation panics).
    pub fn detach_array_buffer(&self, v: &JsValue) {
        let _affinity = self.enter_affinity_infallible();
        unsafe { JS_DetachArrayBuffer(self.raw(), v.raw()) }
    }

    /// The global object (owned handle).
    ///
    /// KYVELIX-W140A: hands out a handle into the context, so it enters the
    /// thread-affinity guard like any other engine entry (infallible: a
    /// violation panics). Called from inside guarded entry points
    /// (`register_fn`) it re-enters on the holding thread and bypasses.
    pub fn global(&self) -> JsValue {
        let _affinity = self.enter_affinity_infallible();
        let v = unsafe { ffi::JS_GetGlobalObject(self.ctx.as_ptr()) };
        JsValue::from_raw(self.ctx, v)
    }

    /// KYVELIX-W159A: [`Self::eval_value`] with hard-failure
    /// classification — the low-level form of the seam attachment
    /// (`crate::classify`). The error is returned as the engine-agnostic
    /// [`crate::engine::JsError`] plus its [`crate::selector::ErrorKind`],
    /// so a real deadline / stack / OOM failure reaches the fallback
    /// decision instead of dying as an opaque string.
    pub fn eval_classified(
        &mut self,
        code: &str,
        filename: &str,
    ) -> Result<JsValue, crate::classify::ClassifiedError> {
        self.eval_value(code, filename)
            .map_err(|e| crate::classify::convert_exception(e).into())
    }

    /// KYVELIX-W159A: [`Self::eval_value_with_timeout`] with hard-failure
    /// classification — the deadline path, where a runaway script surfaces
    /// as `InternalError: interrupted`.
    pub fn eval_with_timeout_classified(
        &mut self,
        code: &str,
        filename: &str,
        timeout: std::time::Duration,
    ) -> Result<JsValue, crate::classify::ClassifiedError> {
        self.eval_value_with_timeout(code, filename, timeout)
            .map_err(|e| crate::classify::convert_exception(e).into())
    }

    /// Pop the pending exception as structured `ExceptionInfo`.
    pub(crate) fn take_exception(&self) -> ExceptionInfo {
        crate::profile::inc(&crate::profile::EXC_CALLS);
        let t = crate::profile::start();
        let r = self.take_exception_inner();
        crate::profile::add(&crate::profile::EXC_NS, t);
        r
    }

    fn take_exception_inner(&self) -> ExceptionInfo {
        let exc = unsafe { ffi::JS_GetException(self.ctx.as_ptr()) };
        if ffi::js_value_get_tag(exc) == ffi::JS_TAG_OBJECT as i32 {
            let excv = JsValue::from_raw(self.ctx, exc);
            // Error class name: `name` property, falling back to the
            // constructor name (e.g. Test262Error instances carry no `name`).
            let name = get_str_prop(&excv, "name")
                .filter(|n| !n.is_empty())
                .or_else(|| ctor_name(&excv))
                .unwrap_or_else(|| "Error".to_string());
            let message = get_str_prop(&excv, "message").unwrap_or_default();
            let raw_stack = get_str_prop(&excv, "stack").unwrap_or_default();
            // KYVELIX-W500A: only when a host-fn eval asked for it, capture
            // the thrown object's own custom properties before it is freed.
            if EXC_CAPTURE.with(|c| c.get()) {
                let props = capture_exception_props(&excv);
                EXC_CAPTURED.with(|c| *c.borrow_mut() = Some(props));
            }
            ExceptionInfo {
                name,
                message,
                stack: parse_stack(&raw_stack),
                raw_stack,
            }
        } else {
            let v = JsValue::from_raw(self.ctx, exc);
            ExceptionInfo {
                name: "Error".to_string(),
                message: v.to_display_string(),
                stack: Vec::new(),
                raw_stack: String::new(),
            }
        }
    }

    /// KYVELIX-W500A: evaluate and, on exception, return a structured
    /// [`crate::function::HostError`] preserving the thrown object's custom
    /// own properties (e.g. `__kyNativeUnsupported`). Used by the cdp
    /// `__kyvelix_eval_script` host-fn hook.
    pub(crate) fn eval_value_host_error(
        &self,
        code: &str,
        filename: &str,
    ) -> Result<JsValue, crate::function::HostError> {
        let prev = EXC_CAPTURE.with(|c| c.replace(true));
        EXC_CAPTURED.with(|c| *c.borrow_mut() = None);
        let res = self.eval_value_ref(code, filename);
        EXC_CAPTURE.with(|c| c.set(prev));
        match res {
            Ok(v) => Ok(v),
            Err(info) => {
                let props = EXC_CAPTURED
                    .with(|c| c.borrow_mut().take())
                    .unwrap_or_default();
                Err(crate::function::HostError::from_exception_info(&info, props))
            }
        }
    }
}

thread_local! {
    /// KYVELIX-W500A: set only around `eval_value_host_error`; keeps the
    /// property walk off the normal exception path.
    static EXC_CAPTURE: Cell<bool> = Cell::new(false);
    static EXC_CAPTURED: RefCell<Option<serde_json::Map<String, serde_json::Value>>> =
        RefCell::new(None);
}

/// KYVELIX-W500A: copy own string-keyed properties of a thrown object
/// (excluding name/message/stack) into JSON. Bounded to 64 keys.
fn capture_exception_props(v: &JsValue) -> serde_json::Map<String, serde_json::Value> {
    let mut map = serde_json::Map::new();
    let ctx = v.ctx();
    let mut ptab: *mut ffi::JSPropertyEnum = std::ptr::null_mut();
    let mut plen: u32 = 0;
    let rc = unsafe {
        ffi::JS_GetOwnPropertyNames(ctx, &mut ptab, &mut plen, v.raw(), ffi::JS_GPN_STRING_MASK)
    };
    if rc < 0 {
        unsafe {
            let e = ffi::JS_GetException(ctx);
            ffi::JS_FreeValue(ctx, e);
        }
        return map;
    }
    if !ptab.is_null() {
        let n = plen.min(64);
        for i in 0..n {
            let atom = unsafe { (*ptab.add(i as usize)).atom };
            let cstr = unsafe { ffi::JS_AtomToCString(ctx, atom) };
            if cstr.is_null() {
                continue;
            }
            let key = unsafe { std::ffi::CStr::from_ptr(cstr) }
                .to_string_lossy()
                .into_owned();
            unsafe { ffi::JS_FreeCString(ctx, cstr) };
            if key == "name" || key == "message" || key == "stack" {
                continue;
            }
            let pv = unsafe { ffi::JS_GetProperty(ctx, v.raw(), atom) };
            if ffi::js_value_get_tag(pv) == ffi::JS_TAG_EXCEPTION as i32 {
                unsafe {
                    let e = ffi::JS_GetException(ctx);
                    ffi::JS_FreeValue(ctx, e);
                }
                continue;
            }
            let pval = JsValue::from_raw(
                NonNull::new(ctx).expect("ctx null"),
                pv,
            );
            map.insert(key, pval.to_json());
        }
        unsafe { ffi::JS_FreePropertyEnum(ctx, ptab, plen) };
    }
    map
}

impl Drop for Context {
    fn drop(&mut self) {
        // KYVELIX-W488A: drop the async-host-call pump hook before the
        // context (and its host-fn closures) go away.
        crate::async_host::unregister_context(self.raw() as usize);
        self.unregister_host_fns();
        // KYVELIX-W93A: retire this context's wasm JS-fn table BEFORE the
        // context is freed. The table holds JS values (wasm import
        // callbacks); freeing them after `JS_FreeContext` is UB, and
        // surviving wasm instances must stop calling into this context
        // (they trap with "owning JS context is gone" instead).
        #[cfg(feature = "wasm-wasmtime")]
        crate::wasm::context_dropped(self.raw());
        if self.inner.is_some() {
            // KYVELIX-W62: page contexts are short-lived and the collector
            // is threshold-driven, so the default lifecycle pays for a
            // mid-parse cycle-collection pause that buys nothing (the whole
            // world dies at commit anyway). Run exactly ONE collection at
            // teardown instead. `KYVELIX_GC_ON_DROP=0` opts out; see
            // `crate::gc`.
            //
            // KYVELIX-W69-FIX: the collection runs BEFORE JS_FreeContext.
            // A post-free JS_RunGC crashes when the context held GC-tracked
            // objects (revocable proxies, detached ArrayBuffers, pending
            // promise jobs): the freed context's entries are still walked
            // and JS_FreeValueRT runs with a null rt → SIGSEGV (reproduced
            // by gc_stress test262_mirror_context_churn_proxy_arraybuffer;
            // KYVELIX_GC_ON_DROP=0 made it pass, proving the trigger).
            // Pre-free GC is always safe (context still alive).
            //
            // KYVELIX-W72A: skip the teardown collection when this context is
            // the LAST handle on the runtime (`Arc::strong_count == 1`): the
            // `RuntimeInner` drop runs `JS_FreeRuntime` immediately after,
            // which reclaims the whole heap anyway, so the pre-free
            // `JS_RunGC` is pure overhead on the close-target reaper path
            // (measured ~0.7 ms of the ~4 ms world drop). Contexts on a
            // long-lived runtime (per-frame realms, isolated worlds) keep
            // the collection.
            let last_runtime_handle = self
                .inner
                .as_ref()
                .map(|inner| Arc::strong_count(inner) == 1)
                .unwrap_or(false);
            if crate::gc::run_gc_on_drop() && !last_runtime_handle {
                crate::profile::inc(&crate::profile::DROP_GC_CALLS);
                let t = crate::profile::start();
                unsafe { JS_RunGC(self.rt.as_ptr()) };
                crate::profile::add(&crate::profile::DROP_GC_NS, t);
            }
            // KYVELIX-W272A: retire this context's generation AFTER every
            // internal value teardown above (host fns, the wasm import
            // table, the teardown GC all drop `JsValue`s while the context
            // is still alive) and BEFORE `JS_FreeContext`. Any `JsValue`
            // that outlives this point trips the debug-only guard in
            // `JsValue::drop` instead of silently corrupting the freed
            // QuickJS heap (the W269A SIGSEGV). Release builds compile the
            // call out.
            #[cfg(debug_assertions)]
            crate::liveness::retire(self.gen);
            unsafe { ffi::JS_FreeContext(self.ctx.as_ptr()) };
        }
        // Borrowed facades (inner == None) never free the context.
    }
}

/// KYVELIX-W159A: the `name` jsrt gives engine-level (non-JS) failures so
/// they ride the same error channel as JS exceptions. Classification
/// (`crate::classify`) reads it to map those to [`crate::selector::ErrorKind::Internal`].
pub const ENGINE_ERROR_NAME: &str = "EngineError";

/// Engine-level (non-JS) failure as an `ExceptionInfo`, so bytecode
/// compile/eval failures ride the same error channel as JS exceptions.
fn engine_error(message: String) -> ExceptionInfo {
    ExceptionInfo {
        name: ENGINE_ERROR_NAME.to_string(),
        message,
        stack: Vec::new(),
        raw_stack: String::new(),
    }
}

// Additional QuickJS C API symbols not yet exposed by the `quickjs_ng` FFI
// crate. Declared here to keep the change local to jsrt; both are `JS_EXTERN`
// in the vendored `csrc/quickjs.h` and link from the same static library.
extern "C" {
    fn JS_RunGC(rt: *mut ffi::JSRuntime);
    fn JS_DetachArrayBuffer(ctx: *mut ffi::JSContext, obj: ffi::JSValueConst);
}

fn ctx_runtime(ctx: *mut ffi::JSContext) -> NonNull<ffi::JSRuntime> {
    let rt = unsafe { ffi::JS_GetRuntime(ctx) };
    NonNull::new(rt).expect("JS_GetRuntime returned null")
}

/// KYVELIX-W470A: NUL-terminated filename without a heap allocation for the
/// common short names (stack buffer); falls back to CString for long names
/// or names containing an interior NUL.
fn c_filename<'a>(
    filename: &str,
    buf: &'a mut [u8; 128],
) -> (*const std::os::raw::c_char, Option<CString>) {
    if filename.len() < buf.len() && !filename.as_bytes().contains(&0) {
        buf[..filename.len()].copy_from_slice(filename.as_bytes());
        buf[filename.len()] = 0;
        (buf.as_ptr().cast(), None)
    } else {
        let c = CString::new(filename).unwrap_or_else(|_| CString::new("eval.js").unwrap());
        let p = c.as_ptr();
        (p, Some(c))
    }
}

/// `v.constructor.name`, used as fallback error-class name.
fn ctor_name(v: &JsValue) -> Option<String> {
    let c = CString::new("constructor").ok()?;
    let p = unsafe { ffi::JS_GetPropertyStr(v.ctx(), v.raw(), c.as_ptr()) };
    if ffi::js_value_get_tag(p) != ffi::JS_TAG_OBJECT as i32 {
        unsafe { ffi::JS_FreeValue(v.ctx(), p) };
        return None;
    }
    let cv = JsValue::from_raw(NonNull::new(v.ctx()).expect("ctx null"), p);
    get_str_prop(&cv, "name").filter(|n| !n.is_empty())
}

fn get_str_prop(v: &JsValue, name: &str) -> Option<String> {
    let c = CString::new(name).ok()?;
    let p = unsafe { ffi::JS_GetPropertyStr(v.ctx(), v.raw(), c.as_ptr()) };
    if ffi::js_value_get_tag(p) == ffi::JS_TAG_EXCEPTION as i32 {
        unsafe {
            let e = ffi::JS_GetException(v.ctx());
            ffi::JS_FreeValue(v.ctx(), e);
        }
        return None;
    }
    let pv = JsValue::from_raw(NonNull::new(v.ctx()).expect("ctx null"), p);
    if pv.is_undefined() || pv.is_null() {
        return None;
    }
    Some(pv.to_display_string())
}

/// Parse QuickJS stack frames:
/// `    at fn_name (file.js:3:7)`  or  `    at file.js:1:1`
fn parse_stack(raw: &str) -> Vec<StackFrame> {
    let mut frames = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("at ") else { continue };
        // Split off the function name: `fn (loc)` or bare `loc`.
        let (func, loc) = if let Some(open) = rest.rfind('(') {
            (
                Some(rest[..open].trim().to_string()),
                rest[open + 1..].trim_end_matches(')').to_string(),
            )
        } else {
            (None, rest.to_string())
        };
        // loc = "url:line:col" — url may itself contain ':' (http://...).
        let mut parts: Vec<&str> = loc.rsplitn(3, ':').collect();
        if parts.len() < 3 {
            continue;
        }
        let col = parts.remove(0);
        let ln = parts.remove(0);
        let url = parts.remove(0);
        let (Ok(line), Ok(column)) = (ln.parse::<u32>(), col.parse::<u32>()) else {
            continue;
        };
        frames.push(StackFrame {
            function_name: func,
            url: url.to_string(),
            line,
            column,
        });
    }
    frames
}

// ---------------------------------------------------------------------------
// Tests — KYVELIX-W140A thread-affinity guard
// ---------------------------------------------------------------------------

#[cfg(test)]
mod w140a_tests {
    #[test]
    fn context_records_its_creation_thread() {
        let rt = crate::Runtime::new().expect("runtime");
        let ctx = rt.new_context().expect("context");
        assert_eq!(ctx.created_on_thread(), std::thread::current().id());
    }

    /// A host fn calling back into the engine on the SAME context is
    /// same-thread reentry: the trampoline hands the closure a borrowed
    /// facade (`inner == None`), which bypasses the guard — no violation,
    /// no deadlock.
    #[test]
    fn host_fn_reentry_through_a_facade_bypasses_the_guard() {
        let rt = crate::Runtime::new().expect("runtime");
        let mut ctx = rt.new_context().expect("context");
        ctx.register_fn("__w140a_reenter", 0, |ctx, _args| {
            let v = ctx
                .eval_value("40 + 2", "reenter.js")
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!(v.to_display_string()))
        })
        .expect("register");
        let out = ctx.eval("__w140a_reenter()", "probe.js");
        let value = out.result.expect("reentrant eval must succeed");
        assert_eq!(value.value, Some(serde_json::json!("42")));
    }

    /// The cross-realm pattern the dispatcher uses for frames: a host fn on
    /// the parent context evaluates a SIBLING context of the same runtime
    /// while the parent's eval is still on the stack. One thread, nested —
    /// QuickJS allows it, so the guard must treat it as reentry.
    #[test]
    fn nested_use_of_two_contexts_on_one_thread_is_allowed() {
        use std::sync::Mutex;
        let rt = crate::Runtime::new().expect("runtime");
        let mut parent = rt.new_context().expect("parent");
        let child = std::sync::Arc::new(Mutex::new(rt.new_context().expect("child")));
        let child_fn = std::sync::Arc::clone(&child);
        parent
            .register_fn("__w140a_child_eval", 0, move |_ctx, _args| {
                let mut c = child_fn.lock().expect("child lock");
                let v = c
                    .eval_value("40 + 2", "child.js")
                    .map_err(|e| e.to_string())?;
                Ok(serde_json::json!(v.to_display_string()))
            })
            .expect("register");
        let out = parent.eval("__w140a_child_eval()", "parent.js");
        let value = out.result.expect("nested cross-context eval must succeed");
        assert_eq!(value.value, Some(serde_json::json!("42")));
    }

    /// The engine entry points release the slot when they return, so a
    /// sequence of operations on one thread never trips the guard.
    #[test]
    fn engine_entry_points_release_the_slot() {
        let rt = crate::Runtime::new().expect("runtime");
        let mut ctx = rt.new_context().expect("context");
        assert!(ctx.eval_value("1 + 1", "a.js").is_ok());
        assert!(ctx.eval_value_or_pending("2 + 2", "b.js").is_ok());
        assert!(ctx.compile_bytecode("globalThis.__w140a_bc = 1", "c.js").is_ok());
        ctx.gc();
        let _ = ctx.global();
        assert!(ctx.run_jobs().is_ok());
        // Every entry above acquired and released; a fresh eval still works.
        let out = ctx.eval("3 + 3", "d.js");
        assert_eq!(out.result.expect("eval").value, Some(serde_json::json!(6)));
    }
}
