//! jsrt — QuickJS-NG runtime integration (M3/M10).
//!
//! Safe Rust wrapper over the vendored QuickJS-NG engine, sufficient for
//! CDP `Runtime.evaluate`, promise/microtask draining, and host functions
//! (console.log, DOM bindings later). See readme.md §6.
//!
//! M10 adds: ES modules (import maps, dynamic import), Web Workers (DedicatedWorker, SharedWorker).
//!
//! Quick start:
//! ```no_run
//! use jsrt::Runtime;
//! let rt = Runtime::new().unwrap();
//! let mut ctx = rt.new_context().unwrap();
//! let out = ctx.eval("1 + 1", "repl");
//! assert!(out.result.is_ok());
//! ```

pub mod backends;
/// KYVELIX-W488A — engine-agnostic async host calls (non-blocking fetch):
/// pending tokens + completion queue + promise shim, drained by `run_jobs`.
pub mod async_host;
/// KYVELIX-W159A — hard-failure classification at the JS seam: attaches
/// `ErrorKind` to the engine-agnostic `JsError` so real deadline / stack /
/// OOM failures reach the fallback decision.
pub mod classify;
pub mod context;
/// KYVELIX-W424A — on-demand lazy DOM wrappers over the Rust arena
/// (`WrapperHandle`-keyed), engine-agnostic behind the §5.0 seam.
pub mod dom_wrapper;
pub mod engine;
/// KYVELIX-W755A — engine-level web-surface extras (`performance`,
/// `console`, `Intl`) installed per context on both backends: a real epoch
/// `performance.timeOrigin` (quickjs-ng seeds CLOCK_MONOTONIC ms since boot),
/// the full `console` surface (quickjs-ng ships none), and persona-consistent
/// `Intl` zone/locale/formatting.
pub(crate) mod engine_extras;
/// KYVELIX-W127A — runtime fallback QuickJS → V8. Feature-gated: without
/// `backend-v8` there is no fallback target to compile and the default
/// build is unchanged.
///
/// KYVELIX-W255A: with `backend-v8` the module compiles but stays **inert**
/// until the real `v8` crate lands — the skeleton engine never initializes,
/// so [`FallbackRuntime`] has no secondary engine and its tests skip (see
/// `backends::v8`).
#[cfg(feature = "backend-v8")]
pub mod fallback;
pub mod function;
/// KYVELIX-W62 — env-driven GC tuning (memory limit, GC threshold,
/// single collection at context teardown).
pub mod gc;
pub mod jobs;
/// KYVELIX-W272A — debug-only context-generation guard: `JsValue::drop`
/// asserts its context is still alive before `JS_FreeValue`, turning the
/// W269A use-after-free (drop glue into a freed QuickJS heap) into a
/// deterministic panic. Compiled out entirely in release builds.
#[cfg(debug_assertions)]
mod liveness;
/// KYVELIX-WKA13 — the engine memory guard: one hostile page must not be
/// able to allocate the engine (or the host) to death. Budget knob is
/// `KYVELIX_JS_MEMORY_LIMIT_MB` (default 1024 MiB on the engine path).
pub mod mem_guard;
pub mod modules;
pub mod prelude_disk;
pub mod profile;
pub(crate) mod prelude_split;
pub mod protocol;
pub mod runtime;
/// KYVELIX-REALMS-PHASE4 — frozen-prelude bytecode cache (readme.md §16.1).
pub mod snapshot;
/// KYVELIX-W274A — Test262 conformance runner (strict VM-only tier) behind
/// `make test262`. CLI: `src/bin/jsrt-test262.rs`.
pub mod test262;
pub mod selector;
pub mod value;
pub mod workers;
/// KYVELIX-WKA25 — is the host-fn reply marshalling fast path enabled?
///
/// The seam hands a host function's reply across as a `serde_json::Value`.
/// Turning that tree into a JS value is the half of a host round trip the
/// engine owns, and a DOM-heavy page pays it tens of thousands of times.
/// Two fast paths exist for it, both behind this one switch:
///
/// * QuickJS: a wide compound reply (an object with ≥8 keys, an array with
///   ≥32 elements) is built by QuickJS's own JSON parser in one call
///   instead of N atom-interning property definitions.
/// * JSC: a flat array of scalars (the `[slot, gen, slot, gen, …]` handle
///   list every `querySelectorAll` returns) is built with one
///   `JSObjectMakeArray` instead of a serialise-to-text + parse round trip.
///
/// `KYVELIX_HOST_JSON_NATIVE=0|false|off|no` disables both, which is the
/// A/B control for measuring the change on one artifact (and an operator
/// escape hatch). Default: on.
pub fn host_json_native() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var_os("KYVELIX_HOST_JSON_NATIVE") {
        None => true,
        Some(v) => {
            let s = v.to_string_lossy();
            !(s.is_empty()
                || s == "0"
                || s.eq_ignore_ascii_case("false")
                || s.eq_ignore_ascii_case("off")
                || s.eq_ignore_ascii_case("no"))
        }
    })
}

/// KYVELIX-W737A — per-world QuickJS allocator (`JS_NewRuntime2` +
/// `JSMallocFunctions`, mmap slabs released wholesale at runtime free).
/// See the module docs for the W695A/W697A closed-tab retention evidence.
pub mod world_alloc;

pub use context::{Context, EvalOutcome, ExceptionInfo, StackFrame};
pub use classify::{ClassifiedError, JsErrorClassify};
#[cfg(feature = "backend-v8")]
pub use fallback::{ActiveBackend, FallbackEval, FallbackRuntime};
pub use function::{eval_script_host, HostError, HostFn, HostFnJs, HostJsError};
pub use engine::{
    EngineFeature, JsContextHandle, JsEngine, JsError, JsEventLoop, JsRuntimeHandle, JsValueHandle,
    RuntimeOptions, StackFrame as EngineStackFrame, TimerHandle, WebApiRegistry,
};
pub use modules::{ImportMap, ModuleGraph, ModuleLoader, FileModuleLoader, eval_module, eval_module_namespace, compile_module, instantiate_module, evaluate_module, ModuleCache, register_dynamic_import};
pub use protocol::RemoteObject;
pub use runtime::{Runtime, RuntimeOptions as QuickJsRuntimeOptions};
/// KYVELIX-W269A — per-runtime memory-accounting snapshot
/// (`Runtime::used_memory`) for the 100-tab soak report.
pub use runtime::MemoryUsage;
#[doc(hidden)]
pub use runtime::thread_token_map_entries;
pub use snapshot::{
    cache_enabled, compile_cached, compile_for_handle, install_cached, install_for_handle,
    InstallMode, PreludeBytecode, PreludeCache, PreludeCacheStats, PreludeError, PreludeKey,
    InlineScriptBytecode, InlineScriptCache, InlineScriptCacheStats, InlineScriptKey,
};
/// KYVELIX-W274A — Test262 runner types (strict VM-only tier).
pub use test262::{
    RunMode, RunReport, RunnerConfig, Test262Runner, TestResult, TestStatus, VM_ONLY_TIER,
};
pub use selector::{
    origin_of_url, BackendKind, BackendMap, BackendMapRule, BackendSelector, ErrorKind,
    FallbackPolicy, HeavyJsThresholds, SelectionHints, SelectorConfig, SelectorConfigBuilder,
    SelectionDecision, SelectionReason, WorkloadProfile,
};
pub use value::JsValue;
/// KYVELIX-W87B — real WebAssembly execution (wasmtime) behind the QuickJS
/// backend; `WebAssembly.*` host bridge. Feature-gated: zero-cost when off.
#[cfg(feature = "wasm-wasmtime")]
pub mod wasm;
// KYVELIX-W97A: `debug_shared_worker` / `SharedWorkerDebugInfo` expose the
// shared-worker lifecycle (terminated flag, live port count, last error) for
// hosts and regression tests.
// KYVELIX-W231A: `WorkerKind` / `WorkerScriptPolicy` / `SERVICE_WORKER_PRELUDE`
// expose the service-worker global scope and script-policy propagation.
pub use workers::{WorkerHandle, WorkerOptions, WorkerType, WorkerCredentials, WorkerKind, WorkerScriptPolicy, spawn_worker, SharedWorkerClient, SharedWorkerDebugInfo, MessagePort, WorkerPool, WORKER_PRELUDE, SERVICE_WORKER_PRELUDE, debug_shared_worker};

#[cfg(feature = "wasm-wasmtime")]
pub use wasm::{global_host, WasmHost, WasmVal};

/// KYVELIX-W334A — the **runtime** backend check behind the lazy prelude
/// path: is this engine-agnostic context handle really backed by the
/// JavaScriptCore backend?
///
/// Compile-time `#[cfg(feature = "backend-jsc")]` alone is not enough: on a
/// `backend-jsc` build the selector can still hand out the QuickJS backend
/// (`--js-backend quickjs`, a `--backend-map` rule, a `memory`/`scale`
/// workload profile, or a QuickJS fallback after a JSC failure), so every
/// JSC-only decision must be confirmed against the concrete context type at
/// runtime. Downcasting first also lets the caller evaluate the eager
/// prelude **after** the check instead of before it.
#[cfg(feature = "backend-jsc")]
pub use backends::jsc::jsc_context;

/// Re-export of the raw FFI crate for advanced users (CDP glue, tests).
pub mod ffi {
    pub use quickjs_ng::*;
}

/// KYVELIX-W334A — the "eager source" half of a lazy prelude split.
///
/// It is deliberately a **no-op comment**: the eager text is only
/// meaningful on a JavaScriptCore world (where the assignments are replaced
/// by lazy getters), and [`JscContext::install_lazy_globals_from_source`]
/// owns evaluating the real helper body
/// ([`lazy_prelude_body`]) on the world it knows is JSC.
///
/// A caller that evaluates this on a **QuickJS** world — the W334A audit
/// bug, where a `#[cfg(feature = "backend-jsc")]` block evaluated the eager
/// prelude before any runtime backend check — therefore pays nothing and
/// clobbers no globals; it just takes its normal eager prelude path.
/// See [`crate::backends::jsc::jsc_context`] for the runtime backend check.
pub const LAZY_PRELUDE_EAGER_NOOP: &str = "/* kyvelix-w334a: lazy assignments are installed by JscContext::install_lazy_globals_from_source */";

/// Split a prelude source into an eager source plus lazy assignments.
///
/// KYVELIX-W334A: the returned eager source is [`LAZY_PRELUDE_EAGER_NOOP`] —
/// evaluating it is free on **every** backend, which is what removes the
/// audit bug where a compile-time `backend-jsc` gate evaluated the eager
/// prelude on a world whose selected engine is QuickJS. The lazy
/// assignments are the `(name, initializer)` pairs suitable for
/// `JscContext::install_lazy_global` /
/// `install_lazy_globals_from_source`.
///
/// Strings, template literals, regexes, and nested braces are tracked so
/// multi-line initializers (classes, functions, object literals) are
/// extracted whole.
pub fn split_lazy_assignments(source: &str) -> (String, Vec<(String, String)>) {
    (LAZY_PRELUDE_EAGER_NOOP.to_string(), extract_lazy_assignments(source))
}

// -------------------------------------------------------------------
// KYVELIX-W345A — process-wide memo of the lazy-prelude scan
// -------------------------------------------------------------------
//
// The lazy prelude path is a pure function of the prelude **source**,
// but W334A ran it **per world**: for the real 4.05 MB dom prelude that
// meant a full byte-walk of the source (`extract`), a second walk to
// build the helper body (`lazy_prelude_body`), and a third walk to
// collect every identifier in it (`lazy_names_referenced_by_body`) —
// 87–101 ms and several hundred thousand transient allocations per
// world — only to reject all 89 globals as "not lazy-able" and fall
// back to the eager install (W344A §2.3: the audit measurement). The
// verdict cannot change between worlds, so it is computed **once per
// process** and served from this memo.
//
// Key: a fast 64-bit content hash of the source (no dependency; 8 bytes
// per step, so hashing the 4 MB dom prelude is sub-millisecond — still
// two orders of magnitude cheaper than the scan it replaces). A hash
// collision would serve one prelude's parse for another source; with a
// 64-bit length-folded key over the handful of distinct preludes a
// process sees (dom / fp / console / worker preludes — all `const`
// sources), the worst case is a wrong install verdict that fails closed
// at the caller, and the probability is negligible. Accepted and
// documented rather than paying a source comparison per world.
//
// The memo also removes the per-world allocator churn that W344A §1
// measured as JSC allocation outliers (p99 2.62 ms, max 7.23 ms): the
// three walks above allocate a `Vec` of 89 initializer strings, a
// ~4 MB body, and a `HashSet` of *every* identifier run in the body —
// hundreds of thousands of small allocations — on every world.

/// One memoized [`scan_lazy_assignments`] result — see
/// [`lazy_prelude_scan`].
pub struct LazyPreludeScan {
    /// `(name, initializer)` for every `globalThis.NAME = EXPR` site.
    pub assignments: Vec<(String, String)>,
    /// `source` with every lazy assignment replaced by a `void 0` stub —
    /// what a JSC world evaluates before the getters are installed.
    pub body: String,
    /// The rejection message when the helper body reads the globals it
    /// would defer (this prelude is not lazy-able), or `None` when the
    /// source is lazy-able. An **empty** [`Self::assignments`] is the
    /// caller's separate "not a lazy-prelude shape" rejection and leaves
    /// this `None`.
    pub reject_reason: Option<String>,
    /// KYVELIX-W361A: every global name the assignments' **initializers**
    /// define on the global object — the `globalThis.NAME =` sites (and
    /// `Object.defineProperty(globalThis, 'NAME'` literals) nested inside
    /// them, in first-seen order, de-duplicated.
    ///
    /// A monolithic prelude (the real dom prelude: one top-level
    /// `globalThis.Event = (function(){ …everything… })()` statement)
    /// defines hundreds of globals from inside a single initializer, so a
    /// getter on the assignment's own name alone would leave every other
    /// global `undefined` until that one name is touched. The lazy-unit
    /// installer ([`crate::backends::jsc::JscContext::install_lazy_prelude_unit`])
    /// gates **these** names: the first access to any of them runs the
    /// deferred unit, which defines them all.
    pub triggers: Vec<String>,
    /// KYVELIX-W697A: the deferred-unit source — one
    /// `globalThis.NAME = (EXPR);` line per assignment whose initializer is
    /// at least [`LAZY_UNIT_MIN_INITIALIZER`] bytes — built **once per
    /// process** and shared as an `Arc<str>`.
    ///
    /// Before this, every world rebuilt it: the QuickJS installer cloned the
    /// 4 MB monolithic `Event` initializer (`Vec<(String, String)>`) and then
    /// grew a fresh `String` from 64 KiB to ~4 MB through repeated
    /// `realloc`, and the JSC installer rebuilt the same 4 MB string inside
    /// the unit host fn. That is ~8 MB of pure transient garbage per world
    /// (W427A measured "4 MB initializer string clone/world"), and a
    /// create/close soak paid it once per tab — the dominant source of the
    /// large-chunk churn that fragmented the process allocator. The source
    /// is page- and persona-stable, so one memoized `Arc<str>` serves every
    /// world on every thread.
    unit_source: std::sync::OnceLock<std::sync::Arc<str>>,
}

/// KYVELIX-W697A: smallest initializer that is deferred into the lazy unit
/// instead of installed per-assignment. Shared by both backends so they
/// agree on which source the [`LazyPreludeScan::lazy_unit_source`] memo
/// holds.
pub const LAZY_UNIT_MIN_INITIALIZER: usize = 32_768;

impl LazyPreludeScan {
    /// `(name, initializer)` pairs whose initializer is large enough to be
    /// deferred as one unit, in prelude order.
    pub fn large_assignments(&self) -> impl Iterator<Item = (&str, &str)> {
        self.assignments
            .iter()
            .filter(|(_, initializer)| initializer.len() >= LAZY_UNIT_MIN_INITIALIZER)
            .map(|(name, initializer)| (name.as_str(), initializer.as_str()))
    }

    /// The memoized deferred-unit source (`Arc<str>`, process-shared).
    ///
    /// Empty when the prelude has no large initializer (the caller then
    /// fails closed to the eager install, exactly as before).
    pub fn lazy_unit_source(&self) -> std::sync::Arc<str> {
        std::sync::Arc::clone(
            self.unit_source.get_or_init(|| {
                let mut unit = String::with_capacity(1 << 16);
                for (name, initializer) in self.large_assignments() {
                    unit.push_str("globalThis.");
                    unit.push_str(name);
                    unit.push_str(" = (");
                    unit.push_str(initializer.trim_end_matches(';').trim());
                    unit.push_str(");\n");
                }
                std::sync::Arc::from(unit)
            }),
        )
    }
}

static LAZY_PRELUDE_SCANS: std::sync::OnceLock<
    std::sync::RwLock<std::collections::HashMap<u64, std::sync::Arc<LazyPreludeScan>>>,
> = std::sync::OnceLock::new();

fn lazy_prelude_scans()
-> &'static std::sync::RwLock<std::collections::HashMap<u64, std::sync::Arc<LazyPreludeScan>>>
{
    LAZY_PRELUDE_SCANS.get_or_init(|| std::sync::RwLock::new(std::collections::HashMap::new()))
}

/// Fast 64-bit content hash for the [`lazy_prelude_scan`] memo key.
///
/// FxHash-style (8 bytes per step via a rotating multiply), so hashing
/// the 4 MB dom prelude stays sub-millisecond — the whole point of
/// W345A is that the per-world cost must be the hash, never the scan.
/// The length is folded in at the end so two sources that agree on
/// every 8-byte word cannot collide through the zero-padded tail.
pub fn prelude_source_hash(source: &str) -> u64 {
    const K: u64 = 0x51_7c_c1_b7_27_22_0a_95;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let bytes = source.as_bytes();
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let word = u64::from_le_bytes(chunk.try_into().expect("chunks_exact(8) is 8 wide"));
        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
    }
    let rest = chunks.remainder();
    if !rest.is_empty() {
        let mut tail = [0u8; 8];
        tail[..rest.len()].copy_from_slice(rest);
        h = (h.rotate_left(5) ^ u64::from_le_bytes(tail)).wrapping_mul(K);
    }
    h ^ (bytes.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// Is this source's lazy verdict already memoized? (`true` = a later
/// [`lazy_prelude_scan`] for the same source is a cache hit, no scan.)
///
/// Test/observability helper for the W345A memo: it makes the
/// "scan runs once per process, not per world" property assertable.
pub fn lazy_prelude_scan_is_cached(source: &str) -> bool {
    lazy_prelude_scans()
        .read()
        .unwrap()
        .contains_key(&prelude_source_hash(source))
}

/// KYVELIX-W697A: number of memoized lazy-prelude scans.
///
/// The memo is keyed by prelude *content*, so it must stay at the number of
/// distinct preludes the process has seen (dom, fp, worker, …) — never grow
/// with worlds or tabs. Paired with [`LazyPreludeScan::lazy_unit_source`]
/// (one `Arc<str>` per scan, not per world) this is the plateau invariant for
/// the per-world prelude path: a create/close soak that grows this count
/// leaked a per-world prelude source.
#[doc(hidden)]
pub fn lazy_prelude_scan_cache_len() -> usize {
    lazy_prelude_scans().read().map(|g| g.len()).unwrap_or(0)
}

/// The memoized scan of `source`: the first call runs
/// [`scan_lazy_assignments`] (+ the referenced-globals check) once, and
/// every call after it — for any world, any thread — is a hash + memo
/// hit returning a shared [`std::sync::Arc`] clone (no re-scan, no
/// re-allocation of the parse).
pub fn lazy_prelude_scan(source: &str) -> std::sync::Arc<LazyPreludeScan> {
    let key = prelude_source_hash(source);
    if let Some(hit) = lazy_prelude_scans().read().unwrap().get(&key) {
        return std::sync::Arc::clone(hit);
    }
    let (body, assignments) = scan_lazy_assignments(source);
    let reject_reason = if assignments.is_empty() {
        None
    } else {
        let referenced = lazy_names_referenced_by_body(&body, &assignments);
        (!referenced.is_empty()).then(|| {
            format!(
                "jsc: the helper body references {}/{} of the globals it would defer ({} …) — \
                 this prelude is not lazy-able; install it eagerly",
                referenced.len(),
                assignments.len(),
                referenced.iter().take(8).cloned().collect::<Vec<_>>().join(", "),
            )
        })
    };
    let scan = std::sync::Arc::new(LazyPreludeScan {
        triggers: initializer_trigger_names(&assignments),
        assignments,
        body,
        reject_reason,
        unit_source: std::sync::OnceLock::new(),
    });
    lazy_prelude_scans()
        .write()
        .unwrap()
        .insert(key, std::sync::Arc::clone(&scan));
    scan
}

/// The memoized W345A lazy-prelude **verdict** for `source`: may it take
/// the lazy install path? `false` means "skip straight to the eager
/// install" — either the source has no `globalThis.NAME = EXPR` shape,
/// or its helper body references the globals it would defer. The scan
/// behind it runs once per process (see [`lazy_prelude_scan`]).
pub fn lazy_prelude_eligible(source: &str) -> bool {
    let scan = lazy_prelude_scan(source);
    !scan.assignments.is_empty() && scan.reject_reason.is_none()
}

/// KYVELIX-W361A — engine-agnostic entry point for the JSC **lazy prelude
/// unit** install.
///
/// A monolithic prelude (the real dom prelude: one top-level
/// `globalThis.Event = (function(){ …everything… })()` statement that
/// defines hundreds of globals from inside a single initializer) cannot
/// use the per-assignment getter path
/// ([`crate::backends::jsc::JscContext::install_lazy_globals_from_source`])
/// — a getter on the assignment's own name would leave every other global
/// `undefined` until that one name is touched. This wrapper installs a
/// *unit*: a getter/setter pair on **every** global the initializer
/// defines (the [`LazyPreludeScan::triggers`] set), all sharing one
/// deferred evaluation of the initializer plus the caller's `extras`
/// (sources that must run after the deferred surface exists — the fp
/// prelude, canvas repair, …). The first access to any gated global runs
/// the unit once; every other access sees the materialized value.
///
/// Returns the number of gated globals. Every non-JavaScriptCore world
/// (and a `backend-jsc`-less build) answers `Err`, so the caller's eager
/// install path stays the universal fallback — no engine type is named at
/// the call site and no `#[cfg]` is needed there.
///
/// KYVELIX-W377A: the wrapper also serves **QuickJS** worlds (the default
/// backend) through `backends::quickjs::lazy_unit` — the W361A unit was
/// JavaScriptCore-only, so default-backend worlds always compiled + ran the
/// whole 4 MB prelude even when no DOM global was ever read. The backend is
/// decided at runtime from the concrete context (JSC downcast first, then
/// the QuickJS global-object downcast); a non-JSC/QuickJS handle (AOT) still
/// answers `Err` so the caller installs its prelude eagerly.
pub fn install_lazy_prelude_unit(
    ctx: &mut dyn crate::engine::JsContextHandle,
    source: &str,
    extras: &[&str],
) -> Result<usize, String> {
    #[cfg(feature = "backend-jsc")]
    if let Some(jsc) = jsc_context(ctx) {
        return jsc.install_lazy_prelude_unit(source, extras);
    }
    if crate::snapshot::native_context(ctx).is_some() {
        return crate::backends::quickjs::lazy_unit::install_lazy_prelude_unit(ctx, source, extras);
    }
    Err("jsrt: context has no lazy prelude unit installer (not QuickJS/JSC)".to_string())
}

/// Is `b` a byte that may appear inside a JS identifier?
fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// May a `/` at this point start a regular-expression literal? Division is
/// the alternative; `prev` (the last significant code byte) and `word` (the
/// identifier run just scanned) carry the "an expression may follow" signal.
fn regex_allowed(prev: u8, word: &str) -> bool {
    if matches!(
        prev,
        0 | b'(' | b',' | b'=' | b':' | b'{' | b'[' | b'!' | b'&' | b'|' | b'?' | b';'
            | b'+' | b'-' | b'*' | b'%' | b'<' | b'>' | b'~' | b'^'
    ) {
        return true;
    }
    // A keyword that ends an expression-free context: `return /re/`, …
    matches!(
        word,
        "return"
            | "typeof"
            | "instanceof"
            | "in"
            | "of"
            | "new"
            | "delete"
            | "void"
            | "throw"
            | "case"
            | "do"
            | "else"
            | "yield"
            | "await"
    )
}

/// Does `text` contain a `,` that is not nested inside a bracket, brace,
/// string, template or regex?
///
/// A comma sequence (`a = 1, b = 2`) means the statement assigns more than
/// one target, so collapsing it to a single lazy getter would drop the other
/// bindings — those statements stay in the eager body.
fn has_top_level_comma(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut depth: i32 = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_template = false;
    let mut in_regex = false;
    let mut backslash = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if backslash {
            backslash = false;
            i += 1;
            continue;
        }
        if in_single || in_double || in_template || in_regex {
            let closing = match (in_single, in_double, in_template, in_regex) {
                (true, _, _, _) => b'\'',
                (_, true, _, _) => b'"',
                (_, _, true, _) => b'`',
                _ => b'/',
            };
            if b == b'\\' {
                backslash = true;
            } else if b == closing {
                in_single = false;
                in_double = false;
                in_template = false;
                in_regex = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                if depth > 0 {
                    depth -= 1;
                }
            }
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b'`' => in_template = true,
            b'/' if i == 0 => in_regex = true,
            b',' if depth == 0 => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

/// Scan `source` into `(helper_body, assignments)`.
///
/// `helper_body` is `source` with every `globalThis.NAME = EXPR;` initializer
/// replaced by `void 0;`, so evaluating it runs the prelude's helper/setup
/// code — the top-level functions and variables the lazy initializers
/// reference — without compiling any initializer. Only the JavaScriptCore
/// installer ([`JscContext::install_lazy_globals_from_source`]) evaluates it,
/// and only once it knows its world is JSC, so a non-JSC world never pays
/// for it.
fn scan_lazy_assignments(source: &str) -> (String, Vec<(String, String)>) {
    let bytes = source.as_bytes();
    // KYVELIX-W345A: one pre-sized String, not a `Vec<String>` of chunks
    // — the old shape allocated (and copied through) ~2× the initializer
    // bytes per assignment before a final `concat`, which W344A §1 saw as
    // allocation-outlier fodder on the JSC world-init path.
    let mut body = String::with_capacity(bytes.len() + 64);
    let mut assignments: Vec<(String, String)> = Vec::new();
    let mut last_copy = 0usize;
    let mut i = 0usize;

    // One scanner over the whole file, so the statement that owns an
    // assignment ends at the brace/paren depth it *started* at. (The old
    // per-assignment scan required depth 0, which made every assignment
    // inside an `if (...) { ... }` block run away to EOF and swallow the
    // rest of the prelude into one bogus initializer.)
    let mut depth: i32 = 0;
    let mut paren: i32 = 0;
    let mut template_depth: i32 = -1;
    let mut regex_class: i32 = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_template = false;
    let mut in_regex = false;
    let mut backslash = false;
    // Last significant (non-whitespace, non-comment) code byte, and the
    // identifier run just scanned — both feed `regex_allowed`.
    let mut prev: u8 = 0;
    let mut word_start = 0usize;
    let mut word_end = 0usize;
    // The lazy assignment being scanned: statement start offset, the brace
    // and paren depths it started at, the initializer start offset, and the
    // global's name.
    let mut stmt: Option<(usize, i32, i32, usize, String)> = None;

    while i < bytes.len() {
        let b = bytes[i];
        // Escapes, and string / template / regex bodies, consume bytes
        // verbatim — a quote or brace inside one is never syntax.
        if backslash {
            backslash = false;
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\\' {
                backslash = true;
            } else if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' {
                backslash = true;
            } else if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_template {
            if b == b'\\' {
                backslash = true;
                i += 1;
                continue;
            }
            if b == b'`' {
                in_template = false;
                template_depth = -1;
                i += 1;
                continue;
            }
            if b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                depth += 1;
                template_depth = depth;
                i += 2;
                continue;
            }
            if b == b'{' {
                depth += 1;
                i += 1;
                continue;
            }
            if b == b'}' {
                if template_depth >= 0 && depth == template_depth {
                    // This `}` closes the `${ ... }` substitution, not a
                    // brace of the surrounding code.
                    depth -= 1;
                    template_depth = -1;
                } else if depth > 0 {
                    depth -= 1;
                }
                i += 1;
                continue;
            }
            i += 1;
            continue;
        }
        if in_regex {
            if b == b'\\' {
                backslash = true;
            } else if b == b'[' {
                regex_class += 1;
            } else if b == b']' && regex_class > 0 {
                regex_class -= 1;
            } else if b == b'/' && regex_class == 0 {
                in_regex = false;
            }
            i += 1;
            continue;
        }
        // Comments are skipped whole, so a quote or brace inside one can
        // never desynchronise the scanner.
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if b == b'/' && regex_allowed(prev, &source[word_start..word_end]) {
            in_regex = true;
            regex_class = 0;
            i += 1;
            continue;
        }
        // A lazy-assignment site: `globalThis.NAME =` — not `===`, `!==`,
        // `=>`, `||=`, `+=`, and not a member target like `globalThis.X.y =`
        // (those stay in the eager body). The site must also be a real
        // *statement* start: `(globalThis.X = expr).push(m)` is an
        // assignment inside an expression, and replacing it with a
        // `void 0` stub would leave `(globalThis.X = void 0;)` — a syntax
        // error in the helper body.
        let at_word_boundary = i == 0 || !is_name_byte(bytes[i - 1]);
        let at_statement_start = matches!(prev, 0 | b';' | b'{' | b'}' | b':');
        if stmt.is_none()
            && at_word_boundary
            && at_statement_start
            && bytes[i..].starts_with(b"globalThis.")
        {
            let name_start = i + "globalThis.".len();
            let mut name_end = name_start;
            while name_end < bytes.len() && is_name_byte(bytes[name_end]) {
                name_end += 1;
            }
            let name = std::str::from_utf8(&bytes[name_start..name_end])
                .unwrap_or("")
                .to_string();
            let mut j = name_end;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let is_plain_assign = j < bytes.len()
                && bytes[j] == b'='
                && (j + 1 >= bytes.len() || (bytes[j + 1] != b'=' && bytes[j + 1] != b'>'));
            if is_plain_assign {
                let mut k = j + 1;
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                stmt = Some((i, depth, paren, k, name));
            }
        }
        // The statement ends at a `;` at the depth the assignment started at,
        // or where the block / paren group that contains it closes (ASI: an
        // assignment with no trailing semicolon).
        if let Some((start, stmt_depth, stmt_paren, expr_start, name)) = stmt.take() {
            let semicolon = b == b';' && depth == stmt_depth && paren == stmt_paren;
            let block_closed = b == b'}' && depth <= stmt_depth;
            let group_closed = b == b')' && paren <= stmt_paren;
            if semicolon || block_closed || group_closed {
                let initializer = source[expr_start..i].trim().to_string();
                let top_level_comma = has_top_level_comma(&initializer);
                if !initializer.is_empty() && !top_level_comma {
                    assignments.push((name.clone(), initializer));
                    // The initializer collapses to `void 0` in the helper
                    // body: it costs nothing to run, keeps comma expressions
                    // and `for` heads valid, and the lazy getter replaces the
                    // property right after.
                    body.push_str(&source[last_copy..start]);
                    body.push_str("globalThis.");
                    body.push_str(&name);
                    body.push_str(" = void 0;");
                    last_copy = if semicolon { i + 1 } else { i };
                    if semicolon {
                        // The `;` itself is significant code: it is what
                        // makes the next statement start "statement-start".
                        prev = b';';
                        i += 1;
                    }
                    continue;
                }
                // A comma sequence (`a = 1, b = 2`) or an initializer the
                // scanner cannot bound: keep the statement in the eager body
                // rather than guessing — the world still gets the globals.
                stmt = None;
                continue;
            }
            stmt = Some((start, stmt_depth, stmt_paren, expr_start, name));
        }
        match b {
            b'{' => depth += 1,
            b'}' => {
                if depth > 0 {
                    depth -= 1;
                }
            }
            b'(' => paren += 1,
            b')' => {
                if paren > 0 {
                    paren -= 1;
                }
            }
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b'`' => in_template = true,
            _ => {}
        }
        if is_name_byte(b) {
            if i == 0 || !is_name_byte(bytes[i - 1]) {
                word_start = i;
            }
            word_end = i + 1;
        } else if !b.is_ascii_whitespace() {
            prev = b;
        }
        i += 1;
    }
    if last_copy < bytes.len() {
        body.push_str(&source[last_copy..]);
    }
    (body, assignments)
}


/// Extract all `globalThis.NAME = EXPR` assignments from `source`.
///
/// KYVELIX-W345A: served from the per-process memo
/// ([`lazy_prelude_scan`]) — the scan runs once per source, not once per
/// world — so this is a hash + `Vec` clone after the first call.
pub fn extract_lazy_assignments(source: &str) -> Vec<(String, String)> {
    lazy_prelude_scan(source).assignments.clone()
}

/// The eager helper body of a lazy prelude: `source` with every lazy
/// assignment removed (see [`scan_lazy_assignments`]).
///
/// This is what [`JscContext::install_lazy_globals_from_source`](crate::backends::jsc::JscContext::install_lazy_globals_from_source)
/// evaluates on a JavaScriptCore world before installing the lazy getters — the installer
/// evaluates it, not the caller, so a non-JSC world never pays for it.
///
/// KYVELIX-W345A: served from the per-process memo ([`lazy_prelude_scan`]).
pub fn lazy_prelude_body(source: &str) -> String {
    lazy_prelude_scan(source).body.clone()
}

/// Which of the lazy assignment `names` does the helper `body` reference?
///
/// A prelude whose **load-time body** reads the globals it installs cannot
/// be made lazy: deferring them leaves the body running against `undefined`
/// (e.g. `Object.defineProperty(globalThis.Animation, …)` running right
/// after `globalThis.Animation = class …` was deferred). The real dom
/// prelude does exactly that, which is why
/// [`JscContext::install_lazy_globals_from_source`](crate::backends::jsc::JscContext::install_lazy_globals_from_source)
/// rejects it — and rejecting it *before* evaluating the body keeps that
/// rejection free instead of paying a second full parse of the prelude.
///
/// The `globalThis.NAME = void 0;` stubs this module's splitter writes into
/// the body are not references, so they are skipped. A name only mentioned
/// inside a string or a comment still counts as a reference: that is
/// conservative (the prelude stays eager), never wrong.
pub fn lazy_names_referenced_by_body(body: &str, names: &[(String, String)]) -> Vec<String> {
    // One pass over the body collecting every identifier run, so the check
    // costs one scan of the prelude instead of one scan per global.
    let prefix = "globalThis.";
    let mut identifiers: std::collections::HashSet<String> = std::collections::HashSet::new();
    let bytes = body.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if is_name_byte(bytes[i]) && (i == 0 || !is_name_byte(bytes[i - 1])) {
            let mut end = i;
            while end < bytes.len() && is_name_byte(bytes[end]) {
                end += 1;
            }
            // Skip the splitter's own `globalThis.NAME = void 0;` stubs. Compared as
            // bytes so a multi-byte character before the identifier cannot
            // panic on a non-char-boundary slice.
            let is_stub = i >= prefix.len()
                && &bytes[i - prefix.len()..i] == prefix.as_bytes()
                && body[end..].starts_with(" = void 0;");
            if !is_stub {
                identifiers.insert(body[i..end].to_string());
            }
            i = end;
            continue;
        }
        i += 1;
    }
    names.iter()
        .filter(|(name, _)| identifiers.contains(name.as_str()))
        .map(|(name, _)| name.clone())
        .collect()
}

/// KYVELIX-W361A: every global name the assignments' initializers define.
///
/// Scans each initializer for the two shapes that publish a global:
/// `globalThis.NAME = …` (a plain or compound assignment — a comparison
/// `==`/`===`/`<=`/`>=`/`!=` is not an assignment) and
/// `Object.defineProperty(globalThis, 'NAME'` / `"NAME"` literals. Names
/// are returned in first-seen order, de-duplicated.
///
/// The scanner is the same string/template/regex/comment state machine the
/// splitter ([`scan_lazy_assignments`]) uses — a `globalThis.` inside a
/// string, a comment or a regex is not a definition, and a template's
/// `${ … }` substitutions are tracked so a brace or backtick inside one
/// cannot desynchronise the walk. It runs once per source through the
/// [`lazy_prelude_scan`] memo, so the cost is paid on the first world of
/// the process, not per world.
///
/// A false positive is NOT harmless (it would gate — and after the unit
/// runs, erase — a global the unit never defines), so the extraction is
/// deliberately conservative: only code-position sites count.
fn initializer_trigger_names(assignments: &[(String, String)]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let prefix = b"globalThis.";
    let global_word = b"globalThis";
    let define_word = b"defineProperty";

    for (_, initializer) in assignments {
        let source = initializer.as_str();
        let bytes = source.as_bytes();
        let mut depth: i32 = 0;
        let mut paren: i32 = 0;
        let mut template_depth: i32 = -1;
        let mut regex_class: i32 = 0;
        let mut in_single = false;
        let mut in_double = false;
        let mut in_template = false;
        let mut in_regex = false;
        let mut backslash = false;
        let mut prev: u8 = 0;
        let mut word_start = 0usize;
        let mut word_end = 0usize;
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if backslash {
                backslash = false;
                i += 1;
                continue;
            }
            if in_single {
                if b == b'\\' {
                    backslash = true;
                } else if b == b'\'' {
                    in_single = false;
                }
                i += 1;
                continue;
            }
            if in_double {
                if b == b'\\' {
                    backslash = true;
                } else if b == b'"' {
                    in_double = false;
                }
                i += 1;
                continue;
            }
            if in_template {
                if b == b'\\' {
                    backslash = true;
                    i += 1;
                    continue;
                }
                if b == b'`' {
                    in_template = false;
                    template_depth = -1;
                    i += 1;
                    continue;
                }
                if b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                    depth += 1;
                    template_depth = depth;
                    i += 2;
                    continue;
                }
                if b == b'{' {
                    depth += 1;
                    i += 1;
                    continue;
                }
                if b == b'}' {
                    if template_depth >= 0 && depth == template_depth {
                        depth -= 1;
                        template_depth = -1;
                    } else if depth > 0 {
                        depth -= 1;
                    }
                    i += 1;
                    continue;
                }
                i += 1;
                continue;
            }
            if in_regex {
                if b == b'\\' {
                    backslash = true;
                } else if b == b'[' {
                    regex_class += 1;
                } else if b == b']' && regex_class > 0 {
                    regex_class -= 1;
                } else if b == b'/' && regex_class == 0 {
                    in_regex = false;
                }
                i += 1;
                continue;
            }
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
            if b == b'/' && regex_allowed(prev, &source[word_start..word_end]) {
                in_regex = true;
                regex_class = 0;
                i += 1;
                continue;
            }
            // `globalThis.NAME = …` — an assignment, not a comparison and
            // not a member target (`globalThis.X.y =`). The 10 bytes before
            // the dot must be exactly `globalThis` at a word boundary (so
            // `myglobalThis.NAME =` is not a match).
            if b == b'.'
                && i >= global_word.len()
                && &bytes[i - global_word.len()..i] == global_word
                && (i == global_word.len() || !is_name_byte(bytes[i - global_word.len() - 1]))
                && (i + 1 >= bytes.len() || is_name_byte(bytes[i + 1]))
            {
                let name_start = i + 1;
                let mut name_end = name_start;
                while name_end < bytes.len() && is_name_byte(bytes[name_end]) {
                    name_end += 1;
                }
                let mut j = name_end;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                let is_assignment = j < bytes.len()
                    && bytes[j] == b'='
                    && (j + 1 >= bytes.len() || bytes[j + 1] != b'=')
                    && (j == 0 || !matches!(bytes[j - 1], b'=' | b'!' | b'<' | b'>'));
                if is_assignment {
                    let name = &source[name_start..name_end];
                    // `__ky*` engine-internal globals are never gated: the
                    // dispatcher's `__ky` sweep reads every `__ky*` own
                    // property after the prelude installs, and a getter on
                    // one of them would fire the whole unit at world
                    // creation (defeating the laziness for every tab).
                    // Before the unit runs they are not own properties at
                    // all, so the sweep never sees them; after it runs the
                    // initializer's plain assignments publish them exactly
                    // as the eager path does.
                    if !name.starts_with("__ky") && seen.insert(name.to_string()) {
                        names.push(name.to_string());
                    }
                }
                // Fall through: the `.` and the name bytes are ordinary
                // code bytes for the state machine (word/prev tracking),
                // and the walk resumes at the next byte.
            }
            // `Object.defineProperty(globalThis, 'NAME'` / `"NAME"`.
            if b == b'('
                && i >= define_word.len()
                && &bytes[i - define_word.len()..i] == define_word
                && (i == define_word.len() || !is_name_byte(bytes[i - define_word.len() - 1]))
            {
                let mut k = i + 1;
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                // The receiver is the bare `globalThis` word (no dot — the
                // call is `defineProperty(globalThis, 'NAME', …)`).
                if bytes[k..].starts_with(global_word) {
                    k += global_word.len();
                    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if k < bytes.len() && bytes[k] == b',' {
                        k += 1;
                        while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                            k += 1;
                        }
                        let quote = if k < bytes.len() { bytes[k] } else { 0 };
                        if quote == b'\'' || quote == b'"' {
                            let value_start = k + 1;
                            let mut value_end = value_start;
                            while value_end < bytes.len() && bytes[value_end] != quote {
                                value_end += 1;
                            }
                            let name = &source[value_start..value_end];
                            if !name.is_empty()
                                && !name.starts_with("__ky")
                                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
                                && seen.insert(name.to_string())
                            {
                                names.push(name.to_string());
                            }
                        }
                    }
                }
            }
            match b {
                b'{' => depth += 1,
                b'}' => {
                    if depth > 0 {
                        depth -= 1;
                    }
                }
                b'(' => paren += 1,
                b')' => {
                    if paren > 0 {
                        paren -= 1;
                    }
                }
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'`' => in_template = true,
                _ => {}
            }
            if is_name_byte(b) {
                if i == 0 || !is_name_byte(bytes[i - 1]) {
                    word_start = i;
                }
                word_end = i + 1;
            } else if !b.is_ascii_whitespace() {
                prev = b;
            }
            i += 1;
        }
    }
    names
}
#[cfg(test)]
mod w361a_trigger_tests {
    use super::initializer_trigger_names;

    #[test]
    fn w361a_triggers_from_a_monolithic_initializer() {
        let assignments = vec![(
            "Carrier".to_string(),
            "(function () {\n  'use strict';\n  globalThis.Alpha = class Alpha {};\n  if (typeof globalThis.Beta === 'undefined') { globalThis.Beta = 1; }\n  Object.defineProperty(globalThis, 'Gamma', { value: 2, writable: true, configurable: true });\n  var re = /globalThis.Fake = 1/; var s = \"globalThis.AlsoFake = 2\";\n  return globalThis.Alpha;\n})()".to_string(),
        )];
        let names = initializer_trigger_names(&assignments);
        assert_eq!(names, vec!["Alpha".to_string(), "Beta".to_string(), "Gamma".to_string()],
            "plain + guarded + defineProperty sites, nothing from the regex or the string");
    }
}
