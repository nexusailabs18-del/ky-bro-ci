//! JavaScript runtime (one `JSRuntime`) — owns contexts and global limits.
//!
//! Lifetime: `Runtime` and `Context` share an internal handle
//! (`Arc<RuntimeInner>`); the engine runtime is freed only when both are
//! gone, so drop order never matters.

use std::ffi::c_int;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::context::Context;
use crate::ffi;
use crate::snapshot::InlineScriptCache;

/// KYVELIX-W82A: `JS_UpdateStackTop` is exported by the vendored quickjs-ng
/// C library (quickjs.h) but not yet declared in its Rust FFI bindings, so it
/// is declared here (same symbol, same signature).
///
/// KYVELIX-W83A: same for `JS_SetPropSourceLoc` (property-level source locs
/// for member accesses — Error.stack Chrome/V8 parity).
mod stack_top_ffi {
    use crate::ffi::JSRuntime;
    unsafe extern "C" {
        pub fn JS_UpdateStackTop(rt: *mut JSRuntime);
        pub fn JS_SetPropSourceLoc(rt: *mut JSRuntime, v: bool);
    }
}

// ---------------------------------------------------------------------------
// KYVELIX-W140A: thread-affinity guard (shared-world runtime safety)
// ---------------------------------------------------------------------------
//
// A QuickJS runtime is NOT thread-safe: two threads inside one runtime at the
// same time race on the atom table, the GC heap and the context list — silent
// memory corruption, not a clean error. That matters most for the AOT
// **shared-world runtime** (W136A N1, the default): ONE process-wide runtime
// fronts every world of every target, so any two hosts touching their worlds
// concurrently race on the same heap.
//
// The audit behind this guard (W140A) found:
//   * the CDP dispatcher runs on a multi-threaded tokio runtime (up to 8
//     workers), so a world context created on worker A is routinely used
//     later on worker B — SEQUENTIALLY, serialized by the target's mutex.
//     W82A's `refresh_stack_top` exists precisely because evals legitimately
//     run on a different thread than the runtime-creating one. A hard
//     "created-on == used-on" check would therefore false-positive on the
//     host's normal operation.
//   * the actual hazard is CONCURRENT use. So the guard enforces the
//     QuickJS contract exactly: **one thread inside a runtime at a time**.
//     Sequential migration stays allowed (and is recorded per context via
//     `Context::created_on_thread` for the audit trail).
//
// Cost: one lock-free CAS + one thread-local read per engine entry, no
// allocation. `KYVELIX_JS_AFFINITY=panic|error|off` overrides the action
// (default: `panic` in debug builds, `error` in release builds).
//
// IMPLEMENTATION RULE for new entry points: bind the guard to a name
// (`let _affinity = self.enter_affinity()?;`) so it is held for the WHOLE
// operation. A bare statement (`self.enter_affinity()?;` or
// `if let Err(v) = self.enter_affinity() { .. }`) drops the temporary at
// the end of the statement and leaves the operation itself unguarded —
// that bug shipped once (W140A) and `tests/w140a_thread_affinity.rs::
// run_jobs_holds_the_guard_for_the_whole_pump` is the regression test.
//
// Guarded entry points (every path that touches the runtime):
//   * `Runtime::{new_context, set_prop_source_loc}`;
//   * `Context::{eval_value, eval_value_or_pending, eval_value_with_timeout,
//     eval_bytecode, compile_bytecode, gc, global, detach_array_buffer}`
//     (the plain `eval` / `eval_with_timeout` wrappers funnel through
//     `eval_value`, so the guard is entered exactly once per engine call);
//   * `jobs::run_jobs`, `function::{register_fn, register_fn_js}`,
//     `modules::{eval_module, eval_module_namespace, compile_module,
//     instantiate_module, evaluate_module}`,
//     `snapshot::{compile_with_flags, install, deserialize_only,
//     install_timed}`, and the worker message-dispatch `JS_Call` paths.
//
// Deliberately OUTSIDE the guard:
//   * `Context::take_exception` — only reachable while the caller already
//     holds the slot (it clears the pending exception of the eval that
//     just ran on this thread);
//   * `Context::raw` / `raw_rt` / `Runtime::raw_rt` /
//     `snapshot::install_raw` — `unsafe` internal API whose callers already
//     hold affinity;
//   * `JsValue` property ops — a `JsValue` carries no runtime handle, so
//     the guard cannot be entered from it; the host serializes value use
//     per target, and the next engine entry on the racing side is refused;
//   * `Runtime::{set_interrupt_handler, install_deadline, clear_deadline,
//     gc_threshold}` — Rust-side state (mutex/atomics), no QuickJS call.

/// Process-wide thread-token source: every thread gets a stable small id for
/// the lifetime of the process (tokens are never reused, so a stale token can
/// never be mistaken for a live holder).
///
/// KYVELIX-W565A: the diagnostic map entry is removed by `ThreadToken`'s
/// thread-local destructor when the thread exits, so churning threads (worker
/// spawn/teardown, per-request pools) cannot grow the map without bound.
/// Tokens are still never reused: a removed token simply resolves to `None`.
static NEXT_THREAD_TOKEN: AtomicU32 = AtomicU32::new(1);

type ThreadIdMap = std::collections::HashMap<u32, std::thread::ThreadId>;

fn thread_id_map() -> &'static Mutex<ThreadIdMap> {
    static MAP: OnceLock<Mutex<ThreadIdMap>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(ThreadIdMap::new()))
}

struct ThreadToken(u32);

impl Drop for ThreadToken {
    fn drop(&mut self) {
        if let Ok(mut g) = thread_id_map().lock() {
            g.remove(&self.0);
        }
    }
}

thread_local! {
    static THREAD_TOKEN: ThreadToken = {
        let token = NEXT_THREAD_TOKEN.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut g) = thread_id_map().lock() {
            g.insert(token, std::thread::current().id());
        }
        ThreadToken(token)
    };
}

/// This thread's affinity token (cheap: one TLS read after first use).
fn current_thread_token() -> u32 {
    THREAD_TOKEN.with(|t| t.0)
}

/// KYVELIX-W565A: diagnostic count of live affinity-token map entries (one
/// per thread that has entered the engine and is still alive). Never grows
/// with thread churn because `ThreadToken`'s TLS destructor removes the
/// entry on thread exit.
#[doc(hidden)]
pub fn thread_token_map_entries() -> usize {
    thread_id_map().lock().map(|g| g.len()).unwrap_or(0)
}
#[cfg(test)]
fn thread_id_map_len() -> usize {
    thread_token_map_entries()
}

/// KYVELIX-W504A: approximate current stack pointer (address of a stack
/// local; stacks grow down on x86_64/aarch64). Used only to decide whether
/// the stack guard needs re-pointing at a shallower eval entry.
#[inline(always)]
fn current_stack_ptr() -> usize {
    let marker = 0u8;
    std::hint::black_box(&marker) as *const u8 as usize
}

/// Diagnostic ThreadId for a token (only read on a violation).
fn thread_id_of(token: u32) -> Option<std::thread::ThreadId> {
    thread_id_map().lock().ok().and_then(|g| g.get(&token).copied())
}

/// What the thread-affinity guard does when a runtime is entered while
/// another thread is inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AffinityAction {
    /// `panic!` with a clear message — the debug default. A cross-thread
    /// concurrent use is a host bug; failing loudly in dev/CI is the point.
    Panic,
    /// Refuse the call: fallible engine entry points return an error through
    /// the seam; entry points without an error channel still panic (they
    /// would otherwise race the runtime). The release default.
    Error,
    /// Disabled — the host takes full responsibility for serialization.
    Off,
}

/// Resolve the process-wide guard action (`KYVELIX_JS_AFFINITY`).
///
/// Values: `panic`, `error`, `off`. Unset (or unrecognized) means `panic` in
/// debug builds and `error` in release builds. Read once per process.
pub fn affinity_action() -> AffinityAction {
    static ACTION: OnceLock<AffinityAction> = OnceLock::new();
    *ACTION.get_or_init(|| match std::env::var("KYVELIX_JS_AFFINITY").as_deref() {
        Ok("panic") => AffinityAction::Panic,
        Ok("error") => AffinityAction::Error,
        Ok("off") | Ok("0") => AffinityAction::Off,
        _ => {
            if cfg!(debug_assertions) {
                AffinityAction::Panic
            } else {
                AffinityAction::Error
            }
        }
    })
}

/// One detected violation: a runtime was entered while another thread was
/// inside it.
#[derive(Debug, Clone)]
pub(crate) struct AffinityViolation {
    holder_token: u32,
    holder_thread: Option<std::thread::ThreadId>,
    current_thread: std::thread::ThreadId,
}

impl AffinityViolation {
    /// The clear, actionable message (panic text / seam error text).
    pub(crate) fn message(&self) -> String {
        let holder = match self.holder_thread {
            Some(tid) => format!("{tid:?} (affinity token {})", self.holder_token),
            None => format!("another thread (affinity token {})", self.holder_token),
        };
        format!(
            "KYVELIX-W140A thread-affinity violation: this QuickJS runtime is already in use \
             on another thread (held by {holder}, entered from {:?}). A QuickJS runtime is not \
             thread-safe: worlds on a shared runtime must be used from one thread at a time \
             (or fully serialized by the host). Serialize the call, give the world its own \
             runtime, or set KYVELIX_JS_AFFINITY=off to take responsibility yourself.",
            self.current_thread,
        )
    }

    /// The violation as an engine-level `ExceptionInfo`, so it rides the
    /// same in-band error channel as JS exceptions (release-mode `Error`
    /// action) and surfaces through the seam as `JsError`.
    pub(crate) fn into_exception(self) -> crate::context::ExceptionInfo {
        crate::context::ExceptionInfo {
            name: "EngineError".to_string(),
            message: self.message(),
            stack: Vec::new(),
            raw_stack: String::new(),
        }
    }
}

/// The per-runtime thread-affinity slot: the lock-free core of the guard.
///
/// Kept as its own `Send + Sync` struct (a token plus a diagnostic
/// `ThreadId`) so the guard semantics are unit-testable without a live
/// QuickJS runtime, and so the guard never has to borrow the runtime it
/// protects.
#[derive(Debug)]
pub(crate) struct AffinitySlot {
    /// `0` = the runtime is free; otherwise the token of the thread
    /// currently inside it. KYVELIX-W470A: the diagnostic ThreadId is
    /// resolved from the process-wide token map only on a violation, so
    /// entry/exit is a single CAS/store with no mutex.
    active_token: AtomicU32,
}

impl AffinitySlot {
    pub(crate) const fn new() -> Self {
        Self {
            active_token: AtomicU32::new(0),
        }
    }

    /// KYVELIX-W140A: enter the slot with an explicit action (tests
    /// exercise every branch deterministically through this entry).
    ///
    /// * free runtime → acquire the slot for this thread;
    /// * slot held by THIS thread → same-thread reentry (a host fn calling
    ///   back into the engine on the thread that already holds the runtime):
    ///   allowed, no new slot, bypassed guard;
    /// * slot held by ANOTHER thread → violation (concurrent use);
    /// * action `Off` → bypassed guard, zero enforcement.
    pub(crate) fn enter_affinity_with(
        self: &Arc<Self>,
        action: AffinityAction,
    ) -> Result<AffinityGuard, AffinityViolation> {
        if action == AffinityAction::Off {
            return Ok(AffinityGuard::bypassed());
        }
        let token = current_thread_token();
        match self
            .active_token
            .compare_exchange(0, token, Ordering::AcqRel, Ordering::Acquire)
        {
            // Acquired: hand out the owning guard.
            Ok(_) => Ok(AffinityGuard {
                slot: Some(Arc::clone(self)),
            }),
            // Held by this very thread: reentry (host fn → engine call).
            // Allowed — the outer entry keeps owning the slot.
            Err(holder) if holder == token => Ok(AffinityGuard::bypassed()),
            // Held by another thread: concurrent use of a non-thread-safe
            // runtime. Resolve the holder's ThreadId from the token map.
            Err(holder) => Err(AffinityViolation {
                holder_token: holder,
                holder_thread: thread_id_of(holder),
                current_thread: std::thread::current().id(),
            }),
        }
    }
}

/// RAII proof that the current thread owns the runtime for the duration of
/// one engine operation. Dropping it releases the slot (panic-safe: a host-fn
/// panic unwinds through the guard, so the slot can never leak).
///
/// A bypassed guard (`slot == None`) owns no slot: it is handed out for
/// borrowed facades (host-fn trampolines run on the thread that already
/// holds the runtime), for same-thread reentry, and when the guard is off.
#[derive(Debug)]
pub(crate) struct AffinityGuard {
    slot: Option<Arc<AffinitySlot>>,
}

impl AffinityGuard {
    /// A guard that owns no slot: borrowed facades (host-fn trampolines),
    /// same-thread reentry, and the disabled action all use it.
    pub(crate) fn bypassed() -> Self {
        Self { slot: None }
    }
}

impl Drop for AffinityGuard {
    fn drop(&mut self) {
        if let Some(slot) = &self.slot {
            slot.active_token.store(0, Ordering::Release);
        }
    }
}

/// Default runtime memory limit: 512 MiB.
///
/// KYVELIX-W59-P2: this is a *hard* cap (QuickJS fails the allocation with
/// `InternalError: out of memory` — never aborts the process), chosen so a
/// runaway page cannot OOM-kill the host (the host has been OOM-killed
/// before) while leaving headroom over the measured per-world live heap
/// (~7 MiB for a 1.4 MB prelude + page objects).
///
/// KYVELIX-W83A: raised 32 MiB → 512 MiB. The 32 MiB cap made the Test262
/// staging/sm stress tests fail with `InternalError: out of memory` (the
/// 2^24-digit `\u{...}` escapes and the 2^21-element `JSON.parse` need a
/// ~40–70 MiB transient heap — verified: they pass at 512 MiB and fail at
/// 32 MiB exactly at the top sizes; no QuickJS-NG internal limit is hit —
/// `JS_STRING_LEN_MAX` is 2^30-1 and the JSON parser has no element cap).
/// The cap only guards shell-like runtimes (`Runtime::new()`: tests, the
/// Test262 runner, qjsc-lite); the **engine path** (`JsEngine::new_runtime`)
/// applies its own budget instead ([`engine_default_memory_limit`], 1 GiB by
/// default since KYVELIX-WKA13 — a hostile page must not be able to OOM the
/// host; operators raise or disable it with `KYVELIX_JS_MEMORY_LIMIT_MB` /
/// `KYVELIX_JS_MEMORY_LIMIT`). Override per runtime via
/// `RuntimeOptions::memory_limit` or process-wide via `KYVELIX_GC_MEM_LIMIT`
/// (bytes; `0` = unlimited; wins over both because it is applied after
/// runtime creation).
pub const DEFAULT_MEMORY_LIMIT: usize = 512 * 1024 * 1024;
/// Default max native stack size for the engine: 1 MiB.
///
/// `JS_SetMaxStackSize(rt, 0)` means *no guard* (deep recursion segfaults
/// the host); the engine path maps `None` to this default. Override via
/// `RuntimeOptions::max_stack_size` or `KYVELIX_JS_STACK_LIMIT` (bytes).
pub const DEFAULT_MAX_STACK_SIZE: usize = 1024 * 1024;

/// Per-runtime options.
#[derive(Debug, Clone)]
pub struct RuntimeOptions {
    /// Hard heap limit for the runtime. Allocation failure beyond this raises
    /// `InternalError: out of memory` in JS (never aborts the process).
    pub memory_limit: usize,
    /// Maximum C stack usage by the engine (guards against deep recursion).
    pub max_stack_size: usize,
    /// Allow `Atomics.wait` to block the host thread (QuickJS
    /// `JS_SetCanBlock`). Browsers keep this `false` — the main-thread
    /// agent must not suspend (spec: AgentCanSuspend() is false, so
    /// `Atomics.wait` throws TypeError). Shell-like hosts (Test262
    /// runners) set it to `true` because the spec test corpus assumes a
    /// suspendable main agent.
    pub can_block: bool,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            memory_limit: DEFAULT_MEMORY_LIMIT,
            max_stack_size: DEFAULT_MAX_STACK_SIZE,
            can_block: false,
        }
    }
}

/// Interrupt handler return contract: return `true` to interrupt execution.
pub type InterruptHandler = Box<dyn FnMut() -> bool + Send + 'static>;

/// KYVELIX-W269A: engine-agnostic memory-accounting snapshot of one runtime
/// (`JS_ComputeMemoryUsage`) — the per-context measurement API for the
/// 100-tab soak report.
///
/// Every field is a byte/object count of the QuickJS allocator's live state
/// at the moment of the call (no heap walk — a cheap field copy, so it is
/// safe to call from a diagnostic/reporting path without the thread-affinity
/// guard). Field-for-field mirror of the C `JSMemoryUsage` struct
/// (`third_party/quickjs-ng/csrc/quickjs.h`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MemoryUsage {
    /// Bytes currently allocated through the runtime allocator — the
    /// headline "used memory" number for the soak report.
    pub malloc_size: i64,
    /// Hard allocator cap (`JS_SetMemoryLimit`; `0` = unlimited).
    pub malloc_limit: i64,
    /// Bytes used by live JS values (objects, strings, arrays, ...).
    pub memory_used_size: i64,
    /// Number of live allocations.
    pub malloc_count: i64,
    /// Number of live JS values.
    pub memory_used_count: i64,
    /// Atom table entries / bytes (atoms are runtime-scoped, so this grows
    /// with distinct property names seen by the runtime).
    pub atom_count: i64,
    /// Atom table bytes.
    pub atom_size: i64,
    /// Live strings / bytes.
    pub str_count: i64,
    /// Live string bytes.
    pub str_size: i64,
    /// Live objects / bytes.
    pub obj_count: i64,
    /// Live object bytes.
    pub obj_size: i64,
    /// Live properties / bytes.
    pub prop_count: i64,
    /// Live property bytes.
    pub prop_size: i64,
    /// Live shapes / bytes.
    pub shape_count: i64,
    /// Live shape bytes.
    pub shape_size: i64,
    /// Live JS functions / bytes / bytecode bytes.
    pub js_func_count: i64,
    /// Live JS function bytes.
    pub js_func_size: i64,
    /// Live JS function bytecode bytes.
    pub js_func_code_size: i64,
    /// Live pc2line tables / bytes.
    pub js_func_pc2line_count: i64,
    /// Live pc2line bytes.
    pub js_func_pc2line_size: i64,
    /// Live C function objects.
    pub c_func_count: i64,
    /// Live arrays.
    pub array_count: i64,
    /// Live fast arrays.
    pub fast_array_count: i64,
    /// Elements held by fast arrays.
    pub fast_array_elements: i64,
    /// Live binary objects (ArrayBuffer / TypedArray).
    pub binary_object_count: i64,
    /// Live binary object bytes.
    pub binary_object_size: i64,
}

impl MemoryUsage {
    /// Convert the raw FFI snapshot into the engine-agnostic form.
    pub(crate) fn from_ffi(u: &ffi::JSMemoryUsage) -> Self {
        Self {
            malloc_size: u.malloc_size,
            malloc_limit: u.malloc_limit,
            memory_used_size: u.memory_used_size,
            malloc_count: u.malloc_count,
            memory_used_count: u.memory_used_count,
            atom_count: u.atom_count,
            atom_size: u.atom_size,
            str_count: u.str_count,
            str_size: u.str_size,
            obj_count: u.obj_count,
            obj_size: u.obj_size,
            prop_count: u.prop_count,
            prop_size: u.prop_size,
            shape_count: u.shape_count,
            shape_size: u.shape_size,
            js_func_count: u.js_func_count,
            js_func_size: u.js_func_size,
            js_func_code_size: u.js_func_code_size,
            js_func_pc2line_count: u.js_func_pc2line_count,
            js_func_pc2line_size: u.js_func_pc2line_size,
            c_func_count: u.c_func_count,
            array_count: u.array_count,
            fast_array_count: u.fast_array_count,
            fast_array_elements: u.fast_array_elements,
            binary_object_count: u.binary_object_count,
            binary_object_size: u.binary_object_size,
        }
    }
}

pub(crate) struct InterruptState {
    handler: Option<InterruptHandler>,
}

/// Current time in milliseconds since the Unix epoch (interrupt-clock base).
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

extern "C" fn interrupt_trampoline(
    _rt: *mut ffi::JSRuntime,
    opaque: *mut std::ffi::c_void,
) -> c_int {
    if opaque.is_null() {
        return 0;
    }
    // SAFETY: `opaque` points at the `RuntimeInner` inside its `Arc`, kept
    // alive by the Arc shared between Runtime/Context; `Drop` detaches this
    // trampoline before the inner struct is freed.
    let inner = unsafe { &*(opaque.cast::<RuntimeInner>()) };
    // 1. Eval deadline (lock-free fast path): polled from the interpreter
    //    loop. Runtime-global, but only armed for the dynamic extent of a
    //    single `eval_*_with_timeout` call — never across the job pump.
    let deadline = inner.deadline_ms.load(Ordering::Relaxed);
    if deadline != 0 && now_ms() >= deadline {
        return 1;
    }
    // 2. Custom handler (engine-agnostic `set_interrupt_handler`).
    // KYVELIX-W63: lock-free fast path — no handler installed → no mutex.
    if !inner.has_handler.load(Ordering::Relaxed) {
        return 0;
    }
    if let Ok(mut guard) = inner.interrupt.lock() {
        if let Some(h) = guard.handler.as_mut() {
            // KYVELIX-W269A: a panicking host handler must NEVER unwind
            // through QuickJS's C interpreter frames — the engine would
            // resume with a corrupted stack (UB, typically a SIGSEGV on
            // the next backward branch). Catch it here and interrupt
            // instead: the eval stops with `InternalError: interrupted`,
            // which rides the normal in-band error channel. Catching also
            // keeps the mutex unpoisoned, so later polls keep working.
            // (Release builds use `panic = "abort"`, where this is inert;
            // the dev/test profile unwinds, which is where a host bug
            // would otherwise escape into C.)
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| h())) {
                Ok(true) => return 1,
                Ok(false) => {}
                Err(_) => {
                    // Disable the broken handler (a handler that panicked
                    // once would otherwise interrupt every later eval on
                    // this runtime), then stop the current execution. The
                    // host can install a fresh handler afterwards.
                    guard.handler.take();
                    inner.has_handler.store(false, Ordering::Release);
                    eprintln!(
                        "jsrt: interrupt handler panicked — handler disabled and execution \
                         interrupted (KYVELIX-W269A: handler panics must not unwind into the \
                         engine)"
                    );
                    return 1;
                }
            }
        }
    }
    0
}

/// Shared engine handle backing both `Runtime` and `Context`.
pub(crate) struct RuntimeInner {
    rt: NonNull<ffi::JSRuntime>,
    /// Eval deadline in ms since the Unix epoch; `0` = none. QuickJS polls
    /// ONE interrupt handler per runtime, so the deadline is runtime-global;
    /// it is armed only around bounded eval windows (`eval_with_timeout`),
    /// never around `run_jobs`, so other contexts' work is never killed by
    /// a deadline they did not set.
    deadline_ms: AtomicI64,
    /// Optional custom interrupt handler (engine-agnostic wiring).
    interrupt: Mutex<InterruptState>,
    /// KYVELIX-W63: lock-free "a custom handler is installed" flag. QuickJS
    /// polls the interrupt trampoline from the interpreter loop on every
    /// backward branch / call; taking the mutex on EVERY poll when no handler
    /// is installed measurably slows all JS execution (google.com inline
    /// script: 2.7 s for 17 KB). With no handler armed, skip the lock.
    has_handler: AtomicBool,
    /// KYVELIX-WKA64: nesting depth of sliced evals on this runtime. The
    /// outermost one arms the probe (see [`RuntimeInner::arm_slice`]); deeper
    /// ones pass through because QuickJS polls one handler per runtime.
    slice_depth: AtomicU32,
    /// KYVELIX-W82A/W504A: thread token whose stack pointer QuickJS's
    /// stack-overflow guard (`rt->stack_top`) currently refers to, plus the
    /// stack pointer recorded at that refresh. `JS_NewRuntime2` captures
    /// `stack_top` on the CREATING thread, but the engine evaluates on tokio
    /// worker threads (2 MiB stacks, different address range) — with a stale
    /// `stack_top` the guard either never fires (worker stack below the
    /// recorded top → deep recursion SIGSEGVs the host) or fires immediately.
    /// W504A: re-point whenever the current thread differs OR the current
    /// stack pointer is ABOVE (shallower than) the recorded one, so a
    /// shallower eval entry on the same thread never inherits a too-low
    /// `stack_limit` (the W91A 16 MiB worker-stack workaround).
    stack_top_token: AtomicU32,
    stack_top_sp: AtomicUsize,
    /// KYVELIX-W140A: the thread-affinity slot (see the module docs above).
    /// One CAS per engine entry; the guard's `Drop` clears it (panic-safe).
    pub(crate) affinity: Arc<AffinitySlot>,
    /// KYVELIX-W373A: per-runtime inline script bytecode cache. Shared across
    /// all contexts of this runtime. Caches compiled bytecode of inline
    /// scripts keyed by source hash, so repeated identical inline scripts
    /// (common in ad-tech / tracking bundles) reuse the bytecode via
    /// `eval_bytecode` instead of re-parsing.
    pub(crate) inline_script_cache: InlineScriptCache,
    /// KYVELIX-W470A: adaptive explicit-GC state (engine-trait `gc()` only).
    /// `last_gc_heap` is the heap size after the last explicit collection;
    /// `gc_skip_budget` counts how many redundant explicit collections to
    /// skip after one that freed < 0.5% of the heap.
    pub(crate) last_gc_heap: AtomicU64,
    pub(crate) gc_skip_budget: AtomicU32,
    /// KYVELIX-W495A: consecutive useless explicit collections (exponential
    /// skip backoff).
    pub(crate) gc_useless_streak: AtomicU32,
    /// KYVELIX-W495A: per-runtime source->bytecode cache for large repeated
    /// `eval_value` sources (load-document / page bundles across navigations).
    pub(crate) eval_script_cache: Arc<crate::snapshot::EvalScriptCache>,
    /// KYVELIX-W737A: this world's private QuickJS allocator
    /// (`JS_NewRuntime2` + `JSMallocFunctions`, mmap slabs), or `None` when
    /// the stock glibc allocator is in use — the **default**, and the only
    /// path on a non-unix target.
    ///
    /// Opt in with `KYVELIX_QJS_WORLD_ALLOC=1`: the slabs are then unmapped
    /// **wholesale** in `Drop`, right after `JS_FreeRuntime`, so a closed
    /// world returns its JS pages to the OS instead of leaving them in a
    /// glibc arena (W737A: the JS half of the W697A closed-tab retention is
    /// fixed by this; the residual growth measured with it on is host-side
    /// and costs +25% on the 100-tab soak — see `crate::world_alloc`).
    world_alloc: Option<NonNull<crate::world_alloc::WorldAlloc>>,
}

impl RuntimeInner {
    /// Attach the interrupt trampoline once. `self` must live inside an
    /// `Arc` (stable address) that outlives the runtime; `Drop` detaches.
    pub(crate) fn attach_trampoline(&self) {
        unsafe {
            ffi::JS_SetInterruptHandler(
                self.rt.as_ptr(),
                Some(interrupt_trampoline),
                (self as *const RuntimeInner).cast_mut().cast(),
            );
        }
    }

    /// Install (replace) the custom interrupt handler slot. The trampoline
    /// is attached once at runtime creation, so this only swaps the slot.
    pub(crate) fn install_handler(&self, handler: Option<InterruptHandler>) {
        self.has_handler.store(handler.is_some(), Ordering::Release);
        if let Ok(mut guard) = self.interrupt.lock() {
            guard.handler = handler;
        }
    }

    /// KYVELIX-WKA64: arm the sliced-eval probe (see [`crate::slice`]) on THIS
    /// runtime for the duration of one engine call.
    ///
    /// A QuickJS runtime polls exactly **one** interrupt handler, so slicing is
    /// runtime-global: the OUTERMOST sliced eval on a runtime installs the
    /// probe, and a sliced eval nested inside it is already covered by the
    /// ambient handler. Nested calls therefore pass through **without**
    /// touching the handler or the cadence — resetting the cadence per nested
    /// script would restart the probe clock and, on a lane of many short
    /// scripts, keep the probe from ever firing (the WKA51 asos shape).
    ///
    /// This is what lets a *borrowed host-fn facade* slice: `__kyvelix_eval_script`
    /// re-enters the engine through a facade that carries no
    /// `Arc<RuntimeInner>`, so before WKA64 `Context::eval_sliced` silently
    /// degraded to an unsliced eval there (`plateau_probes == 0`). The facade
    /// resolves this runtime through the weak registry and arms it here.
    ///
    /// The returned guard restores the caller's handler and the previous
    /// deadline on drop (panic-safe), so a host-fn panic can never leave the
    /// probe armed on the runtime.
    pub(crate) fn arm_slice<'a>(
        &'a self,
        control: &crate::slice::SliceControl,
        ceiling: Option<Duration>,
    ) -> SliceArm<'a> {
        let outermost = self.slice_depth.fetch_add(1, Ordering::AcqRel) == 0;
        if !outermost {
            // An ambient sliced eval already armed the probe for this runtime:
            // keep its handler AND its cadence clock.
            return SliceArm {
                inner: self,
                saved: None,
                _deadline: None,
                armed: false,
            };
        }
        // KYVELIX-WKA108: the cadence spans the LANE, not one evaluation. The
        // first sliced unit of a navigation starts the clock; later scripts
        // (and the job pump) keep it, so a lane of many short scripts is still
        // sampled and a `Plateau` latched in one script stops the rest. Before
        // this the clock restarted at every script boundary and the probe could
        // never fire on a real page lane (`probes == 0`).
        let _ = control.begin_lane();
        let saved = self.take_handler();
        let ctl = control.clone();
        self.install_handler(Some(Box::new(move || ctl.poll_quickjs())));
        // KYVELIX-WKA108: `at_most`, never `arm_deadline`. A sliced eval runs
        // inside the cdp load-document lane, whose caller already armed a
        // stricter bound (the W723A navigation deadline / the W716A 30 s script
        // budget). A plain `arm_deadline` would REPLACE that bound with
        // `now + ceiling` for the slice window — the eval could then outlive the
        // navigation deadline it is documented never to loosen.
        let deadline = match ceiling {
            Some(c) => Some(self.arm_deadline_at_most(c)),
            None => None,
        };
        SliceArm {
            inner: self,
            saved,
            _deadline: deadline,
            armed: true,
        }
    }

    /// KYVELIX-W82A: detach the custom interrupt handler and return it, so
    /// engine-internal evals (e.g. the W82C conformance-shim install in
    /// `Runtime::new_context`) are not killed by a host-installed handler.
    /// The caller restores it with `install_handler`.
    pub(crate) fn take_handler(&self) -> Option<InterruptHandler> {
        let mut guard = self
            .interrupt
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.has_handler.store(false, Ordering::Release);
        guard.handler.take()
    }

    /// KYVELIX-W82A/W504A: re-point QuickJS's stack-overflow guard at the
    /// CURRENT thread's stack pointer when the thread changed OR the current
    /// stack pointer is above (shallower than) the recorded one. Called once
    /// per eval entry; lock-free (two relaxed atomic loads + a TLS token
    /// read). A nested eval at a deeper stack pointer is a no-op, so it can
    /// never tighten the outer eval's guard; a later shallower eval re-points
    /// so the guard fires before the real stack bottom (no SIGSEGV).
    pub(crate) fn refresh_stack_top(&self) {
        let token = current_thread_token();
        let sp = current_stack_ptr();
        let last_token = self.stack_top_token.load(Ordering::Relaxed);
        let last_sp = self.stack_top_sp.load(Ordering::Relaxed);
        if last_token == token && last_sp != 0 && sp <= last_sp {
            return;
        }
        // SAFETY: `rt` is the live runtime and the caller holds the runtime
        // affinity slot (or is the creating thread), so no concurrent use;
        // `JS_UpdateStackTop` only records the current stack pointer and
        // recomputes `stack_limit`.
        unsafe { stack_top_ffi::JS_UpdateStackTop(self.rt.as_ptr()) };
        self.stack_top_token.store(token, Ordering::Relaxed);
        self.stack_top_sp.store(sp, Ordering::Relaxed);
    }

    /// Arm the eval deadline (`timeout` from now). Returns a guard that
    /// restores the previous deadline on drop — nesting-safe (a reentrant
    /// `eval_with_timeout` inside a host fn restores the outer deadline)
    /// and panic-safe (a host-fn panic can never leak the deadline into
    /// later evals or the job pump).
    pub(crate) fn arm_deadline(&self, timeout: Duration) -> DeadlineGuard<'_> {
        let prev = self.deadline_ms.load(Ordering::Relaxed);
        let deadline = now_ms().saturating_add(timeout.as_millis() as i64);
        self.deadline_ms.store(deadline, Ordering::Relaxed);
        DeadlineGuard { inner: self, prev }
    }

    /// KYVELIX-W716A: is a deadline currently armed? Diagnostics only — the
    /// eval funnel asks before arming its own watchdog so it can tell whether
    /// an `interrupted` outcome belongs to an outer caller.
    pub(crate) fn deadline_armed(&self) -> bool {
        self.deadline_ms.load(Ordering::Relaxed) != 0
    }

    /// KYVELIX-W716A: arm `timeout` **without ever extending** an already
    /// armed deadline.
    ///
    /// The watchdog budgets (script eval + job pump) are armed on paths that
    /// can nest inside an explicitly armed deadline (`eval_with_timeout`, the
    /// test262 runner, the CDP settle loop). A plain `arm_deadline` would
    /// replace an earlier (stricter) outer deadline with `now + timeout`,
    /// silently loosening the caller's contract; this variant keeps the
    /// earlier of the two. Restores the previous value on drop, exactly like
    /// `arm_deadline`.
    pub(crate) fn arm_deadline_at_most(&self, timeout: Duration) -> DeadlineGuard<'_> {
        let prev = self.deadline_ms.load(Ordering::Relaxed);
        let want = now_ms().saturating_add(timeout.as_millis() as i64);
        let deadline = if prev != 0 && prev < want { prev } else { want };
        self.deadline_ms.store(deadline, Ordering::Relaxed);
        DeadlineGuard { inner: self, prev }
    }
}

/// RAII guard for an armed eval deadline (see `RuntimeInner::arm_deadline`).
pub(crate) struct DeadlineGuard<'a> {
    inner: &'a RuntimeInner,
    prev: i64,
}

impl Drop for DeadlineGuard<'_> {
    fn drop(&mut self) {
        self.inner
            .deadline_ms
            .store(self.prev, Ordering::Relaxed);
    }
}

/// KYVELIX-W495A: runtime-pointer -> RuntimeInner registry, used by borrowed
/// host-fn facades (which carry no `Arc<RuntimeInner>`) to reach the runtime
/// they actually run on.
///
/// * W495A used it for the per-runtime large-source bytecode cache;
/// * WKA64 uses it to **arm the sliced-eval probe** from a host-fn re-entry
///   (`__kyvelix_eval_script`), where the page's inline script loops live —
///   without it `Context::eval_sliced` silently degraded to an unsliced eval
///   on that shape (`plateau_probes == 0`).
///
/// Weak entries never keep a runtime alive; they are removed on drop.
///
/// The map value is a [`RuntimeReg`] wrapper rather than a bare
/// `Weak<RuntimeInner>`: `RuntimeInner` holds raw `JSRuntime` / allocator
/// pointers and is deliberately not `Send`/`Sync` itself, while the wrapper is
/// only ever touched under the registry mutex (see its `SAFETY` note).
fn runtime_registry() -> &'static Mutex<std::collections::HashMap<usize, RuntimeReg>> {
    static REG: OnceLock<Mutex<std::collections::HashMap<usize, RuntimeReg>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// KYVELIX-WKA64: registry entry — a weak handle to one world's runtime.
///
/// # Safety
///
/// `RuntimeInner` is a non-thread-safe engine object (raw `JSRuntime`,
/// allocator and stack-guard pointers), exactly like `Runtime`/`Context`, which
/// already carry `unsafe impl Send`/`Sync` for the same reason: every engine
/// entry is serialized by the thread-affinity slot (`AffinitySlot`), so a
/// `&RuntimeInner` may migrate between threads sequentially but is never used
/// concurrently. This wrapper adds only the `Weak` itself, and it is upgraded
/// and dropped **under the registry mutex** — the upgraded `Arc` never leaves
/// the calling thread.
struct RuntimeReg(Weak<RuntimeInner>);

// SAFETY: see the `RuntimeReg` docs — the pointer never travels with a live
// engine entry, only the (atomic) weak count does.
unsafe impl Send for RuntimeReg {}
// SAFETY: as above; all access is behind the registry `Mutex`.
unsafe impl Sync for RuntimeReg {}

/// The `RuntimeInner` behind a raw `JSRuntime` pointer, if it is still alive.
///
/// Cheap (one global mutex + a weak upgrade) and only used on facade paths
/// (large nested evals, sliced evals entered from a host fn) — never in a hot
/// loop.
pub(crate) fn runtime_inner_for(rt: *mut ffi::JSRuntime) -> Option<Arc<RuntimeInner>> {
    let g = runtime_registry().lock().ok()?;
    g.get(&(rt as usize))?.0.upgrade()
}

pub(crate) fn runtime_cache_for(rt: *mut ffi::JSRuntime) -> Option<Arc<crate::snapshot::EvalScriptCache>> {
    runtime_inner_for(rt).map(|inner| inner.eval_script_cache.clone())
}

/// KYVELIX-WKA64: RAII guard for [`RuntimeInner::arm_slice`].
///
/// Restores the caller's interrupt handler, then the previous eval deadline
/// (field drop order), then leaves the nesting depth — on every return path,
/// including an unwinding panic from a host fn.
pub(crate) struct SliceArm<'a> {
    inner: &'a RuntimeInner,
    saved: Option<InterruptHandler>,
    /// Hard ceiling armed for this eval; dropped after the handler restore.
    _deadline: Option<DeadlineGuard<'a>>,
    /// `true` when THIS call installed the probe (outermost sliced eval).
    armed: bool,
}

impl Drop for SliceArm<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.inner.install_handler(self.saved.take());
        }
        self.inner.slice_depth.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Drop for RuntimeInner {
    fn drop(&mut self) {
        if let Ok(mut g) = runtime_registry().lock() {
            g.remove(&(self.rt.as_ptr() as usize));
        }
        unsafe {
            // Detach the interrupt callback first: its opaque points into self.
            ffi::JS_SetInterruptHandler(self.rt.as_ptr(), None, std::ptr::null_mut());
            ffi::JS_FreeRuntime(self.rt.as_ptr());
        }
        // KYVELIX-W737A: `JS_FreeRuntime` has just freed the last block of
        // this world through the world allocator, so unmapping the slabs here
        // is safe and returns every page the world ever touched — the whole
        // point of the per-world allocator (glibc can never do this for a
        // freed arena). No-op when the world used the stock allocator.
        unsafe {
            crate::world_alloc::release(self.world_alloc.take());
        }
    }
}

/// A QuickJS runtime. Owns the heap; contexts belong to it.
///
/// `Runtime` is single-threaded (QuickJS runtimes are not thread-safe);
/// it is neither `Send` nor `Sync` by default. We add `unsafe impl Send`
/// to allow storage in Arc<Mutex<...>> guarded by the CDP dispatcher's
/// single-threaded access invariant.
///
/// KYVELIX-W140A: the thread-affinity guard (see the module docs above)
/// enforces that invariant mechanically — one thread inside the runtime at
/// a time. Sequential use from different threads (the tokio-worker
/// migration pattern W82A already supports) stays allowed; concurrent use
/// is caught.
pub struct Runtime {
    pub(crate) inner: Arc<RuntimeInner>,
}

// SAFETY: Runtime contains an Arc<RuntimeInner> which contains a NonNull<JSRuntime>.
// QuickJS runtimes are not thread-safe, but we guarantee single-threaded access by
// guarding all Runtime operations with a Mutex in the CDP dispatcher.
unsafe impl Send for Runtime {}

impl Runtime {
    /// KYVELIX-W140A: enter the runtime's thread-affinity guard for an
    /// operation that mutates runtime state (context creation). Panics on a
    /// violation when the action is `Panic`; otherwise reports it as
    /// [`Error::ThreadAffinity`] through the seam.
    fn enter_affinity(&self) -> Result<AffinityGuard, Error> {
        let action = affinity_action();
        match self.inner.affinity.enter_affinity_with(action) {
            Ok(guard) => Ok(guard),
            Err(v) => match action {
                AffinityAction::Panic => panic!("{}", v.message()),
                _ => Err(Error::ThreadAffinity(v.message())),
            },
        }
    }

    /// KYVELIX-W140A: enter the runtime's thread-affinity guard for an
    /// operation that has NO error channel (`set_prop_source_loc`). A
    /// violation panics under both actions: there is no in-band way to
    /// report it and proceeding would race a non-thread-safe runtime.
    /// `KYVELIX_JS_AFFINITY=off` bypasses entirely.
    fn enter_affinity_infallible(&self) -> AffinityGuard {
        match self.inner.affinity.enter_affinity_with(affinity_action()) {
            Ok(guard) => guard,
            Err(v) => panic!("{}", v.message()),
        }
    }

    /// Create a runtime with default options (512 MiB memory limit).
    pub fn new() -> Result<Self, Error> {
        Self::with_options(RuntimeOptions::default())
    }

    /// Create a runtime with explicit options.
    pub fn with_options(opts: RuntimeOptions) -> Result<Self, Error> {
        // KYVELIX-W737A: give the world its own allocator when the operator
        // opted in (`KYVELIX_QJS_WORLD_ALLOC=1`; off by default — see
        // `crate::world_alloc` for the measurements behind that default).
        // `JS_NewRuntime2` routes EVERY allocation of this runtime — the
        // `JSRuntime` struct itself included (`mf->js_calloc` in
        // `JS_NewRuntime2`) — through the mmap slabs, so
        // `RuntimeInner::drop` can hand the whole world back to the OS in one
        // pass. On failure we fall back to the stock allocator rather than
        // failing the world.
        let mut world_alloc = crate::world_alloc::begin();
        let mut rt = match world_alloc {
            Some(state) => unsafe { crate::world_alloc::new_runtime(state) },
            None => unsafe { ffi::JS_NewRuntime() },
        };
        if rt.is_null() && world_alloc.is_some() {
            // The custom-allocator runtime could not be built (OOM inside
            // `JS_NewRuntime2`): release the slabs and retry on the stock
            // allocator so a world never fails for allocator reasons alone.
            unsafe {
                crate::world_alloc::release(world_alloc.take());
            }
            rt = unsafe { ffi::JS_NewRuntime() };
        }
        let rt = match NonNull::new(rt) {
            Some(rt) => rt,
            None => {
                unsafe {
                    crate::world_alloc::release(world_alloc.take());
                }
                return Err(Error::RuntimeAllocFailed);
            }
        };
        unsafe {
            ffi::JS_SetMemoryLimit(rt.as_ptr(), opts.memory_limit);
            ffi::JS_SetMaxStackSize(rt.as_ptr(), opts.max_stack_size);
            if opts.can_block {
                ffi::JS_SetCanBlock(rt.as_ptr(), true);
            }
        }
        let inner = Arc::new(RuntimeInner {
            rt,
            world_alloc,
            deadline_ms: AtomicI64::new(0),
            interrupt: Mutex::new(InterruptState { handler: None }),
            has_handler: AtomicBool::new(false),
            slice_depth: AtomicU32::new(0),
            // JS_NewRuntime2 already captured stack_top on this (creating)
            // thread via its own JS_UpdateStackTop call; token 0 / sp 0 makes
            // the first refresh re-point explicitly.
            stack_top_token: AtomicU32::new(0),
            stack_top_sp: AtomicUsize::new(0),
            // KYVELIX-W140A: the runtime starts free; the first engine
            // entry claims it for the entering thread.
            affinity: Arc::new(AffinitySlot::new()),
            // KYVELIX-W373A: per-runtime inline script bytecode cache.
            inline_script_cache: InlineScriptCache::new(),
            last_gc_heap: AtomicU64::new(0),
            gc_skip_budget: AtomicU32::new(0),
            gc_useless_streak: AtomicU32::new(0),
            eval_script_cache: Arc::new(crate::snapshot::EvalScriptCache::new()),
        });
        // Attach the interrupt trampoline once; its opaque is the Arc's
        // stable heap address. `RuntimeInner::drop` detaches it.
        inner.attach_trampoline();
        if let Ok(mut g) = runtime_registry().lock() {
            g.insert(rt.as_ptr() as usize, RuntimeReg(Arc::downgrade(&inner)));
        }
        let runtime = Self { inner };
        // KYVELIX-W62: GC tuning. The threshold is always set (env override
        // or `gc::DEFAULT_GC_THRESHOLD`); the memory limit only moves when
        // `KYVELIX_GC_MEM_LIMIT` is set.
        crate::gc::apply_to_runtime(&runtime);
        Ok(runtime)
    }

    /// KYVELIX-W737A: bytes this world's private allocator currently has
    /// mapped (0 when the world uses the stock allocator).
    ///
    /// Diagnostics only: the closed-tab retention report reads it to prove a
    /// world owns its pages and returns them at teardown.
    pub fn world_alloc_bytes(&self) -> usize {
        match self.inner.world_alloc {
            Some(state) => crate::world_alloc::live_bytes(state),
            None => 0,
        }
    }

    /// Create a fresh `JSContext` (fresh global object + intrinsics).
    ///
    /// KYVELIX-W140A: creating a context mutates the runtime (atom table,
    /// context list), so the call enters the thread-affinity guard — two
    /// threads creating worlds on the shared runtime concurrently is
    /// exactly the race the guard exists to catch.
    pub fn new_context(&self) -> Result<Context, Error> {
        crate::profile::inc(&crate::profile::CTX_NEW_CALLS);
        let t = crate::profile::start();
        let r = self.new_context_inner();
        crate::profile::add(&crate::profile::CTX_NEW_NS, t);
        r
    }

    fn new_context_inner(&self) -> Result<Context, Error> {
        let _affinity = self.enter_affinity()?;
        // KYVELIX-W504A: the shim bytecode install below runs JS_ReadObject /
        // JS_EvalFunction on THIS thread; re-point the stack guard first so a
        // context created on a worker thread (different stack range) does not
        // inherit the creating thread's stale stack_top.
        self.inner.refresh_stack_top();
        let ctx = unsafe { ffi::JS_NewContext(self.inner.rt.as_ptr()) };
        let ctx = NonNull::new(ctx).ok_or(Error::ContextAllocFailed)?;
        let mut context = Context::from_raw(Arc::clone(&self.inner), ctx);
        // KYVELIX-W82C: install the engine conformance shims (Iterator
        // helper close semantics, Date set* NaN propagation, DataView
        // byteLength/byteOffset out-of-bounds) once per context, before any
        // consumer prelude (CDP dom-prelude, worker prelude, test262 runner
        // prelude) runs. Set KYVELIX_ENGINE_SHIMS=0 to disable (debugging).
        if engine_shims_enabled() {
            // KYVELIX-W82A: the shim install is engine-internal trusted code,
            // not page code — a host-installed interrupt handler (e.g. a
            // test's always-interrupt handler) must not kill it. Detach the
            // handler for the install window and restore it after.
            let saved_handler = self.inner.take_handler();
            // KYVELIX-W412A: compile the 28 KB shim script once per process
            // and install its bytecode into every new context (saves the
            // per-context parse+compile; ~2.1 ms/world measured on QuickJS).
            // No STRIP_SOURCE: shim functions keep their exact toString
            // semantics (the shim's own mask already covers exposed APIs).
            let install_result = match engine_shims_bytecode(&mut context) {
                Some(bc) => bc.install(&mut context).map(|()| ()).map_err(|e| e.to_string()),
                None => context
                    .eval_value(
                        crate::backends::quickjs::shims::ENGINE_SHIMS_JS,
                        "kyvelix-w82c-engine-shims.js",
                    )
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
            };
            self.inner.install_handler(saved_handler);
            if let Err(e) = install_result {
                return Err(Error::ShimInstallFailed(e));
            }
        }
        // KYVELIX-W755A: engine-level web-surface extras (performance /
        // console / Intl) — installed once per context, below every consumer
        // prelude, so no prelude can capture quickjs-ng's monotonic
        // `performance.timeOrigin` or find the console methods absent.
        if crate::engine_extras::enabled() {
            let saved_handler = self.inner.take_handler();
            let extras_result = match engine_extras_bytecode(&mut context) {
                Some(bc) => bc.install(&mut context).map(|()| ()).map_err(|e| e.to_string()),
                None => context
                    .eval_value(
                        crate::engine_extras::ENGINE_EXTRAS_JS,
                        "kyvelix-w755a-engine-extras.js",
                    )
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
            };
            self.inner.install_handler(saved_handler);
            if let Err(e) = extras_result {
                return Err(Error::ShimInstallFailed(e));
            }
        }
        Ok(context)
    }

    /// Install (replace) the custom interrupt handler. Polled from the
    /// interpreter loop; returning `true` interrupts execution with
    /// `InternalError: interrupted`. `None` clears the handler. The
    /// engine-agnostic `JsRuntimeHandle::set_interrupt_handler` funnels
    /// through here.
    pub fn set_interrupt_handler(&self, handler: Option<InterruptHandler>) {
        self.inner.install_handler(handler);
    }

    /// Interrupt any JS execution once `timeout` has elapsed (deadline
    /// starts now). Stays armed until `clear_deadline`; used by
    /// `Context::eval_with_timeout` (which arms it via a nesting- and
    /// panic-safe guard instead of this raw pair).
    pub fn install_deadline(&self, timeout: Duration) {
        let deadline = now_ms().saturating_add(timeout.as_millis() as i64);
        self.inner.deadline_ms.store(deadline, Ordering::Relaxed);
    }

    /// Clear any deadline armed via `install_deadline`.
    pub fn clear_deadline(&self) {
        self.inner.deadline_ms.store(0, Ordering::Relaxed);
    }

    /// QuickJS-NG version string of the vendored engine (e.g. "0.10.1").
    pub fn engine_version() -> String {
        unsafe {
            let p = ffi::JS_GetVersion();
            if p.is_null() {
                "unknown".to_string()
            } else {
                std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }

    /// Raw runtime pointer (borrowed).
    ///
    /// KYVELIX-REALMS-PHASE4: lets the prelude bytecode cache read the
    /// runtime's memory accounting (`JS_ComputeMemoryUsage`) to prove the
    /// cache costs no more per world than the direct-eval path it replaces.
    #[must_use]
    pub fn raw_rt(&self) -> *mut ffi::JSRuntime {
        self.inner.rt.as_ptr()
    }

    /// KYVELIX-W83A: enable property-level source locations for member
    /// accesses, so `Error.stack` frames point at the property (`obj.prop`
    /// → column of `prop`, `obj[expr]` → column of `[`) like Chrome/V8,
    /// instead of at the object expression start. Off by default on
    /// `Runtime::new()` so precompiled bytecode blobs (qjsc-lite output, the
    /// cdp `prelude_bc.rs` drift guard) stay byte-stable; the engine path
    /// (`backends::quickjs::QuickJsEngine::new_runtime`) and worker realms
    /// turn it on per runtime.
    pub fn set_prop_source_loc(&self, on: bool) {
        // KYVELIX-W140A: `JS_SetPropSourceLoc` mutates runtime state — enter
        // the thread-affinity guard (infallible entry: a violation panics).
        let _affinity = self.enter_affinity_infallible();
        // SAFETY: `raw_rt()` is the live runtime behind `self`.
        unsafe { stack_top_ffi::JS_SetPropSourceLoc(self.raw_rt(), on) }
    }

    /// Current GC threshold in bytes (`JS_GetGCThreshold`): the heap-growth
    /// distance between automatic collections. Verification hook for
    /// `KYVELIX_GC_THRESHOLD` (default: `gc::DEFAULT_GC_THRESHOLD`, 1 MiB).
    #[must_use]
    pub fn gc_threshold(&self) -> usize {
        crate::gc::threshold_of(self.inner.rt.as_ptr())
    }

    /// KYVELIX-W269A: memory-accounting snapshot of this runtime
    /// (`JS_ComputeMemoryUsage`) — the per-context measurement API for the
    /// 100-tab soak report.
    ///
    /// `JS_ComputeMemoryUsage` is a cheap field copy of the allocator's
    /// accounting state (no heap walk), so this is safe to call from a
    /// diagnostic path and does not need the thread-affinity guard. Read it
    /// on a quiescent runtime (between evals) for stable numbers: mid-eval
    /// the counters move with the live heap.
    ///
    /// ```no_run
    /// use jsrt::Runtime;
    /// let rt = Runtime::new().unwrap();
    /// let before = rt.used_memory().malloc_size;
    /// let mut ctx = rt.new_context().unwrap();
    /// let _ = ctx.eval("globalThis.__big = new Array(100000).fill(1)", "page.js");
    /// let after = rt.used_memory().malloc_size;
    /// assert!(after > before, "live heap must show up in the accounting");
    /// ```
    #[must_use]
    pub fn used_memory(&self) -> MemoryUsage {
        let mut usage = ffi::JSMemoryUsage::default();
        // SAFETY: `rt` is the live runtime behind `self`; `usage` is a
        // valid out-pointer.
        unsafe { ffi::JS_ComputeMemoryUsage(self.inner.rt.as_ptr(), &mut usage) };
        MemoryUsage::from_ffi(&usage)
    }

    /// KYVELIX-W269A: QuickJS heap bytes currently allocated on this runtime
    /// (`MemoryUsage::malloc_size`) — the headline per-context number for
    /// the soak report.
    #[must_use]
    pub fn heap_bytes(&self) -> i64 {
        self.used_memory().malloc_size
    }

    /// KYVELIX-W373A: inline script bytecode cache stats.
    #[must_use]
    pub fn inline_script_cache_stats(&self) -> crate::snapshot::InlineScriptCacheStats {
        self.inner.inline_script_cache.stats()
    }
}

/// Memory limit the engine path (`JsEngine::new_runtime`) applies when the
/// engine-agnostic `RuntimeOptions::memory_limit` is `None`.
///
/// **1 GiB by default** (KYVELIX-WKA13). The cap used to be *unlimited*
/// (W83A) on the reasoning that a cap "buys no RSS reduction for
/// well-behaved pages" — true, but it also bought no protection: one hostile
/// page could allocate until the cgroup or the host died (WKA10: the WPT
/// `html5lib_url.html` fixture at 3.14 GB / 132 % CPU; 2026-12-24 host
/// OOM-kill at 11.6 GB RSS). `KYVELIX_JS_MEMORY_LIMIT_MB` (MiB; `0` =
/// unlimited) or the legacy `KYVELIX_JS_MEMORY_LIMIT` (bytes) override it;
/// `KYVELIX_GC_MEM_LIMIT` wins over both when set because [`crate::gc`]
/// applies it after runtime creation. See [`crate::mem_guard`] for the full
/// contract and the per-backend enforcement.
pub fn engine_default_memory_limit() -> usize {
    crate::mem_guard::engine_memory_budget()
}

/// Stack guard the engine path applies when the engine-agnostic
/// `RuntimeOptions::max_stack_size` is `None`.
///
/// KYVELIX-W82A: the engine path used to pass `0` (guard OFF) because
/// KYVELIX-W64 found that a 1 MiB guard broke every `Runtime.evaluate` —
/// but that was a `stack_top` bug, not a size bug: `JS_NewRuntime2` captures
/// `stack_top` on the runtime-CREATING thread while the engine evaluates on
/// tokio worker threads (2 MiB stacks at a different address range), so the
/// guard compared the worker's `sp` against a foreign stack top. With
/// per-thread `refresh_stack_top` at eval entry (W82A), the guard is correct
/// on whatever thread runs the eval, so the engine path now defaults to the
/// same 1 MiB guard as `Runtime::new()` — deep JS recursion (bot-check stack
/// probes on creepjs-replica / bot.sannysoft) throws a catchable
/// `RangeError: Maximum call stack size exceeded` instead of SIGSEGVing the
/// 2 MiB tokio worker. `KYVELIX_JS_STACK_LIMIT` (bytes; `0` = no guard)
/// overrides; it must stay below the eval thread's stack size (tokio worker
/// default 2 MiB) minus the Rust frames above eval entry.
pub fn engine_default_max_stack_size() -> usize {
    match std::env::var("KYVELIX_JS_STACK_LIMIT") {
        Ok(v) => crate::gc::parse_bytes(&v).unwrap_or(0),
        Err(_) => DEFAULT_MAX_STACK_SIZE,
    }
}

/// jsrt error type (allocation/setup failures; JS errors are in-band).
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("JS_NewRuntime returned null (out of memory)")]
    RuntimeAllocFailed,
    #[error("JS_NewContext returned null (out of memory)")]
    ContextAllocFailed,
    /// KYVELIX-W82C: the per-context engine conformance shim failed to
    /// install — the engine refuses to run with unpatched builtins.
    #[error("engine shim install failed: {0}")]
    ShimInstallFailed(String),
    /// KYVELIX-W140A: the runtime was entered from a second thread while
    /// another thread was inside it (concurrent use of a non-thread-safe
    /// runtime). Only produced when the guard action is `Error`; the
    /// `Panic` action fails before this point.
    #[error("{0}")]
    ThreadAffinity(String),
}

/// KYVELIX-W82C: whether the per-context engine shims are installed.
/// `KYVELIX_ENGINE_SHIMS=0` disables them (debugging only); read once.
fn engine_shims_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("KYVELIX_ENGINE_SHIMS")
            .map(|v| v != "0")
            .unwrap_or(true)
    })
}

/// KYVELIX-W412A: process-wide compiled bytecode for the engine shim script.
///
/// Compiled on the first context creation through the real QuickJS compiler
/// (plain `JS_WRITE_OBJ_BYTECODE`, no source stripping so the shim source and
/// `Function.prototype.toString` behavior stay identical to direct eval).
/// Later contexts `JS_ReadObject` + `JS_EvalFunction` the same blob instead
/// of re-parsing 28 KB of shim JS per world.
fn engine_shims_bytecode(
    ctx: &mut Context,
) -> Option<std::sync::Arc<crate::snapshot::PreludeBytecode>> {
    static BYTECODE: OnceLock<std::sync::Arc<crate::snapshot::PreludeBytecode>> = OnceLock::new();
    if let Some(bc) = BYTECODE.get() {
        return Some(std::sync::Arc::clone(bc));
    }
    let compiled = crate::snapshot::PreludeBytecode::compile_with_flags(
        ctx,
        crate::backends::quickjs::shims::ENGINE_SHIMS_JS,
        "kyvelix-w82c-engine-shims.js",
        ffi::JS_WRITE_OBJ_BYTECODE,
    )
    .ok()?;
    let arc = std::sync::Arc::new(compiled);
    let _ = BYTECODE.set(std::sync::Arc::clone(&arc));
    Some(BYTECODE.get().cloned().unwrap_or(arc))
}

/// KYVELIX-W755A: process-wide compiled bytecode for the engine extras unit
/// (same pattern as [`engine_shims_bytecode`]): parse once per process,
/// `JS_ReadObject` + `JS_EvalFunction` in every later context.
fn engine_extras_bytecode(
    ctx: &mut Context,
) -> Option<std::sync::Arc<crate::snapshot::PreludeBytecode>> {
    static BYTECODE: OnceLock<std::sync::Arc<crate::snapshot::PreludeBytecode>> = OnceLock::new();
    if let Some(bc) = BYTECODE.get() {
        return Some(std::sync::Arc::clone(bc));
    }
    let compiled = crate::snapshot::PreludeBytecode::compile_with_flags(
        ctx,
        crate::engine_extras::ENGINE_EXTRAS_JS,
        "kyvelix-w755a-engine-extras.js",
        ffi::JS_WRITE_OBJ_BYTECODE,
    )
    .ok()?;
    let arc = std::sync::Arc::new(compiled);
    let _ = BYTECODE.set(std::sync::Arc::clone(&arc));
    Some(BYTECODE.get().cloned().unwrap_or(arc))
}
// ---------------------------------------------------------------------------
// Tests — KYVELIX-W140A thread-affinity guard
// ---------------------------------------------------------------------------

#[cfg(test)]
mod w140a_tests {
    use super::*;

    /// The process-wide default: `panic` in debug builds (test builds are
    /// debug), `error` in release builds. `KYVELIX_JS_AFFINITY` overrides.
    #[test]
    fn affinity_action_defaults_to_panic_in_debug_builds() {
        assert_eq!(affinity_action(), AffinityAction::Panic);
    }

    #[test]
    fn slot_acquires_reentries_and_releases_on_one_thread() {
        let slot = Arc::new(AffinitySlot::new());

        // Free → acquire for this thread.
        let guard = slot
            .enter_affinity_with(AffinityAction::Error)
            .expect("acquire");
        // Same-thread reentry (host fn → engine call) → bypassed guard.
        let reentry = slot
            .enter_affinity_with(AffinityAction::Error)
            .expect("same-thread reentry");
        // Dropping the BYPASSED guard must not release the slot: the outer
        // entry still owns it.
        drop(reentry);
        let probe = Arc::clone(&slot);
        std::thread::spawn(move || {
            assert!(
                probe.enter_affinity_with(AffinityAction::Error).is_err(),
                "the slot must still be held after a bypassed guard drops"
            );
        })
        .join()
        .expect("probe joins");
        // The owning guard releases on drop.
        drop(guard);
        let probe = Arc::clone(&slot);
        std::thread::spawn(move || {
            assert!(
                probe.enter_affinity_with(AffinityAction::Error).is_ok(),
                "the slot must be free after the owning guard drops"
            );
        })
        .join()
        .expect("probe joins");
    }

    #[test]
    fn concurrent_use_from_a_second_thread_is_a_violation() {
        let slot = Arc::new(AffinitySlot::new());
        let guard = slot
            .enter_affinity_with(AffinityAction::Error)
            .expect("acquire");

        let probe = Arc::clone(&slot);
        let message = std::thread::spawn(move || {
            let violation = probe
                .enter_affinity_with(AffinityAction::Error)
                .expect_err("concurrent entry must be refused");
            violation.message()
        })
        .join()
        .expect("probe joins");
        assert!(
            message.contains("KYVELIX-W140A"),
            "violation message must name the wave: {message}"
        );
        assert!(
            message.contains("thread-affinity violation"),
            "violation message must name the failure mode: {message}"
        );

        // Once the holder releases, the other thread may enter.
        drop(guard);
        let probe = Arc::clone(&slot);
        std::thread::spawn(move || {
            let guard = probe
                .enter_affinity_with(AffinityAction::Error)
                .expect("enter after release");
            drop(guard);
        })
        .join()
        .expect("probe joins");
    }

    #[test]
    fn off_action_enforces_nothing() {
        let slot = Arc::new(AffinitySlot::new());
        let guard = slot
            .enter_affinity_with(AffinityAction::Off)
            .expect("off acquire");
        let probe = Arc::clone(&slot);
        std::thread::spawn(move || {
            // Zero enforcement: a second thread also gets a (bypassed) guard.
            assert!(probe.enter_affinity_with(AffinityAction::Off).is_ok());
        })
        .join()
        .expect("probe joins");
        drop(guard);
    }

    /// The guard's `Drop` runs while a panic unwinds, so a panicking engine
    /// operation can never leak the slot and wedge the runtime forever.
    #[test]
    fn a_panic_while_holding_the_slot_releases_it() {
        let slot = Arc::new(AffinitySlot::new());
        let probe = Arc::clone(&slot);
        let caught = std::panic::catch_unwind(move || {
            let _guard = probe
                .enter_affinity_with(AffinityAction::Error)
                .expect("acquire");
            panic!("boom while holding the affinity slot");
        });
        assert!(caught.is_err(), "the closure must have panicked");
        let guard = slot
            .enter_affinity_with(AffinityAction::Error)
            .expect("slot must be free again after the unwind");
        drop(guard);
    }

    /// KYVELIX-W565A: a thread's diagnostic token entry must be removed when
    /// the thread exits, so thread churn (each thread creating/dropping its
    /// own Runtime + Context) cannot grow `thread_id_map` without bound.
    #[test]
    fn thread_token_map_plateaus_across_thread_churn() {
        // Register this test thread's own token before taking the baseline.
        let _ = current_thread_token();
        let baseline = thread_id_map_len();
        let mut all_tokens = Vec::new();
        for round in 0..2 {
            let mut round_tokens = Vec::new();
            for _ in 0..16 {
                let token = std::thread::spawn(|| {
                    let rt = Runtime::new().expect("runtime");
                    let mut ctx = rt.new_context().expect("context");
                    let out = ctx.eval("1 + 1", "w565a-churn.js");
                    assert!(out.result.is_ok(), "eval in churn thread must work");
                    drop(ctx);
                    drop(rt);
                    current_thread_token()
                })
                .join()
                .expect("churn thread joins");
                round_tokens.push(token);
            }
            for token in &round_tokens {
                assert!(
                    thread_id_of(*token).is_none(),
                    "round {round}: token {token} must be removed on thread exit"
                );
            }
            let after = thread_id_map_len();
            assert!(
                after <= baseline,
                "round {round}: thread_id_map must plateau (baseline {baseline}, after {after})"
            );
            all_tokens.extend(round_tokens);
        }
        assert_eq!(all_tokens.len(), 32);
        // Tokens are still never reused even after cleanup.
        let unique: std::collections::HashSet<u32> = all_tokens.iter().copied().collect();
        assert_eq!(unique.len(), all_tokens.len(), "tokens must stay unique");
    }

    /// `Runtime::new_context` mutates the runtime (atom table, context list)
    /// and installs the engine shims through a same-thread reentry; the slot
    /// must be free again once it returns.
    #[test]
    fn new_context_enters_and_releases_the_guard() {
        let rt = Runtime::new().expect("runtime");
        let slot = Arc::clone(&rt.inner.affinity);
        let mut ctx = rt.new_context().expect("context");
        assert_eq!(
            slot.active_token.load(Ordering::Acquire),
            0,
            "new_context must leave the affinity slot free"
        );
        // The context is usable (the shim install re-entered on this thread).
        let out = ctx.eval("1 + 1", "probe.js");
        assert!(out.result.is_ok(), "eval after new_context must work");
        assert_eq!(
            slot.active_token.load(Ordering::Acquire),
            0,
            "eval must leave the affinity slot free"
        );
    }
}
