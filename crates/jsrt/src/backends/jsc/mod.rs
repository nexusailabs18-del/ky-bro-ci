//! JavaScriptCore backend — **real** implementation over the system
//! JavaScriptCore C API (KYVELIX-W279A-FU).
//!
//! This is the second JS engine behind the readme.md §5.0 seam, added for
//! the benchmark comparison the user asked for. KYVELIX-W295A (user
//! directive 2026-12-11): this is the **DEFAULT** engine — the selector's
//! plain default decision ([`BackendSelector::default_backend`](crate::selector::BackendSelector::default_backend))
//! lands here whenever the `backend-jsc` feature is compiled in and the
//! linked library works; QuickJS stays the always-built fallback. JSC is
//! also selectable explicitly per process (`--js-backend jsc` /
//! `force_backend`) or per origin (`--backend-map`), and only when the
//! `backend-jsc` feature is compiled in.
//!
//! ## Role split (user directive, KYVELIX-W281A + W295A)
//!
//! Both engines stay; the roles are split — JSC is the default *and* the
//! **speed** backend, QuickJS is the fallback *and* the memory/scale
//! backend (100-tab soak, perf gates, RSS budgets). The selector exposes
//! that choice as the documented [`WorkloadProfile`](crate::selector::WorkloadProfile)
//! preset (`speed` → this backend, `memory`/`scale` → QuickJS); the
//! `jsc_vs_quickjs` example benchmarks the two on identical workloads.
//!
//! ## What is real here
//!
//! * linking: `build.rs` discovers the **system**
//!   `libjavascriptcoregtk-4.1` through pkg-config (no vendored C, no
//!   cross C toolchain — the reason the V8 backend is still a skeleton);
//! * evaluation: `JSGlobalContextCreate` + `JSEvaluateScript`;
//! * values: the full `JSValueRef` surface (protect/unprotect ownership,
//!   type tags, JSON conversion, property walks);
//! * host functions: `JSObjectMakeFunctionWithCallback` with a C
//!   trampoline that routes back into the engine-agnostic
//!   `register_fn` / `register_fn_js` closures;
//! * GC: `JSGarbageCollect`;
//! * deadlines / interrupts: `JSContextGroupSetExecutionTimeLimit`
//!   (a private-header symbol exported by the system library — see
//!   [`ffi`]), verified empirically on this box before use;
//! * memory guard (KYVELIX-WKA13/WKA22): a per-page budget
//!   (`KYVELIX_JS_MEMORY_LIMIT_MB`, default 1.5 GiB) enforced by that same
//!   watchdog trampoline (cheap cached RSS delta during an eval), a sticky
//!   eval-entry veto, and a group-cached live-heap backstop that only runs
//!   after the world's RSS already grew past its budget — JSC's C API exposes
//!   no hard heap cap, so the backend supplies one. **Default on** since
//!   WKA22 (`KYVELIX_JS_MEMORY_GUARD_JSC=0` disables it,
//!   `KYVELIX_JSC_GUARD_LAYERS` selects layers for cost measurement). See
//!   `crate::mem_guard`.
//!
//! ## Known gaps (honest list)
//!
//! * **Bytecode path uses JSScriptRef + source fallback** — JSC's public C
//!   API exposes no bytecode serialization (no JS_ReadObject/JS_WriteObject
//!   equivalent). This backend uses `JSScriptRef` for in-memory parse caching
//!   and stores source to disk as a fallback. True bytecode serialization
//!   requires the private WebKit API (`generateBytecode`/`encodeCodeBlock`/
//!   `CachedBytecode`) — see `bytecode_shim.cpp` for the C++ shim that
//!   enables it when private headers are available (feature `jsc-bytecode-shim`).
//! * **No heap introspection** — no public heap-size API, so
//!   `heap_bytes()` keeps the seam's `None` default. KYVELIX-W345A went
//!   looking for heap/GC *tuning* for the W344A §1 allocation outliers
//!   (p99 2.62 ms, max 7.23 ms) and confirmed there is none: the system
//!   library's C API exposes exactly `JSGarbageCollect` (a synchronous
//!   full collect, ~free per W344A §5) and no threshold/size knob, so
//!   JSC's GC is not tunable from this backend. The alloc-pressure lever
//!   that *is* ours is process-side: the W345A lazy-prelude verdict memo
//!   removes the per-world prelude scans (~10⁵ transient allocations per
//!   world) from the world-init path.
//! * **Microtasks** — the C API has no public job-queue drain; JSC drains
//!   at API-call boundaries, so `run_jobs` forces the boundary with an
//!   empty evaluation (real drain, no job counter).
//! * **WASM** — JSC has a WASM engine, but this backend does not wire it
//!   through the seam yet (`supports(Wasm) == false`); the QuickJS
//!   wasmtime bridge is QuickJS-specific.
//! * **Web APIs** — the registry installs the same engine-agnostic host
//!   functions as the QuickJS backend (console, timers); the DOM prelude
//!   is not ported to this backend.
//!
//! ## Threading
//!
//! A JSC context is used from exactly one thread at a time (the same
//! discipline the QuickJS backend follows). The `Send`/`Sync` impls below
//! are therefore `unsafe` for the same reason they are on the QuickJS
//! backend: the trait objects must cross thread boundaries, the engine
//! guarantees they do not race.

pub(crate) mod ffi;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::LazyLock;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use crate::engine::PreludeBytecode as EnginePreludeBytecode;
use crate::engine::{
    EngineFeature, InstallMode, JsContextHandle, JsEngine, JsError, JsEventLoop, JsRuntimeHandle,
    JsValueHandle, PreludeBytecode, PreludeCacheStats, PreludeKey, RuntimeOptions, TimerHandle,
    WebApiRegistry,
};
use crate::prelude_disk::{
    blob_checksum, file_name, DISK_HEADER_LEN, DISK_MAGIC, MAX_BLOB_BYTES, MAX_FILENAME_BYTES,
    PRELUDE_PREFIX,
};
use crate::protocol::RemoteObject;
use crate::snapshot::{LruSlab, PRELUDE_CACHE_MAX_BYTES, PRELUDE_CACHE_MAX_ENTRIES};

/// Polling quantum for the execution-time limit, in seconds.
///
/// The interrupt trampoline re-arms itself at this cadence while JS runs,
/// so an installed `set_interrupt_handler` handler is consulted roughly
/// every 50 ms and an `eval_with_timeout` deadline is honoured at the same
/// granularity. The check itself is a deadline comparison at JSC's own
/// trap points (loop back-edges, function entries) — the cost when nothing
/// is armed is zero, because no limit is set at all.
const INTERRUPT_QUANTUM_SECS: f64 = 0.05;

/// Hidden marker property stamped on every host-function object.
///
/// `JSObjectMakeFunctionWithCallback` hands the C trampoline a bare
/// `JSObjectRef` with no user data, so the trampoline recovers the
/// registry key (the host function's name) from this property. It is
/// non-enumerable and non-deletable; a page redefining it can only point
/// one host function at another host function of the same context, which
/// is the same exposure the QuickJS backend has (host functions are
/// ordinary global properties).
const HOST_FN_MARKER: &str = "__kyvelix_host_fn";

/// KYVELIX-W454A: per-host-function routing data stored as the private data
/// of a hidden marker object attached to the function. The trampoline reads
/// it directly (no global context map, no marker string conversion, no
/// HashMap lookup, no mutex per call). Both handles are `Weak` so the marker
/// object never keeps the context or the closure alive past teardown.
struct HostFnData {
    shared: Weak<JscShared>,
    entry: Weak<HostFnEntry>,
    /// KYVELIX-W461A: host-fn name for slow-call profiling.
    name: String,
}

struct MarkerString(ffi::JSStringRef);
// SAFETY: a JSStringRef is an immutable refcounted UTF-16 string; the marker
// string is created once and never released (process lifetime).
unsafe impl Send for MarkerString {}
unsafe impl Sync for MarkerString {}

struct MarkerClass(ffi::JSClassRef);
// SAFETY: a JSClassRef is an immutable refcounted class definition; the
// marker class is created once and never released (process lifetime).
unsafe impl Send for MarkerClass {}
unsafe impl Sync for MarkerClass {}

static HOST_FN_MARKER_STRING: OnceLock<MarkerString> = OnceLock::new();
static HOST_FN_MARKER_CLASS: OnceLock<MarkerClass> = OnceLock::new();

fn host_fn_marker_string() -> ffi::JSStringRef {
    HOST_FN_MARKER_STRING
        .get_or_init(|| unsafe {
            let c = std::ffi::CString::new(HOST_FN_MARKER).expect("marker has no NUL");
            MarkerString(ffi::JSStringCreateWithUTF8CString(c.as_ptr()))
        })
        .0
}

extern "C" fn host_fn_marker_finalize(object: ffi::JSObjectRef) {
    // SAFETY: `object` is a marker object created with `host_fn_marker_class`;
    // its private data is the Box<HostFnData> pointer we stored at creation.
    // JSObjectGetPrivate does not allocate or touch the GC heap.
    unsafe {
        let ptr = ffi::JSObjectGetPrivate(object) as *mut HostFnData;
        if !ptr.is_null() {
            drop(Box::from_raw(ptr));
        }
    }
}

fn host_fn_marker_class() -> ffi::JSClassRef {
    HOST_FN_MARKER_CLASS
        .get_or_init(|| unsafe {
            let mut def = ffi::JSClassDefinition::empty();
            def.class_name = b"KyvelixHostFn\0".as_ptr() as *const std::os::raw::c_char;
            def.finalize = Some(host_fn_marker_finalize);
            MarkerClass(ffi::JSClassCreate(&def))
        })
        .0
}

/// KYVELIX-W454A: process-wide context generation. Bumped whenever a JSC
/// context is created or dropped, so the per-thread host-fn pointer cache
/// below can never serve an entry from a dead context whose function object
/// address was recycled.
static CONTEXT_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

// -------------------------------------------------------------------
// KYVELIX-W461A — opt-in stall profiler (`KYVELIX_JSC_PROFILE=1`).
// -------------------------------------------------------------------
//
// Zero-cost when off (one OnceLock bool check per instrumented site).
// When on, a detached monitor thread prints cumulative/delta counters to
// stderr once per second: eval/host-call wall time, full vs Eden GC time,
// teardown GC time, world-create/prelude-install time, and live contexts
// per group. Used to attribute the 100-tab JSC stalls (GC vs lock wait vs
// world init) without touching cdp/testkit.
static PROF_ENABLED: OnceLock<bool> = OnceLock::new();
static PROF_STARTED: AtomicBool = AtomicBool::new(false);

fn prof_enabled() -> bool {
    *PROF_ENABLED.get_or_init(|| match std::env::var_os("KYVELIX_JSC_PROFILE") {
        None => false,
        Some(v) => {
            let s = v.to_string_lossy();
            !(s.is_empty()
                || s == "0"
                || s.eq_ignore_ascii_case("false")
                || s.eq_ignore_ascii_case("off"))
        }
    })
}

static P_EVAL_NS: AtomicU64 = AtomicU64::new(0);
static P_EVAL_N: AtomicU64 = AtomicU64::new(0);
static P_EVAL_MAX: AtomicU64 = AtomicU64::new(0);
static P_HOST_NS: AtomicU64 = AtomicU64::new(0);
static P_HOST_N: AtomicU64 = AtomicU64::new(0);
static P_HOST_MAX: AtomicU64 = AtomicU64::new(0);
static P_FULLGC_NS: AtomicU64 = AtomicU64::new(0);
static P_FULLGC_N: AtomicU64 = AtomicU64::new(0);
static P_FULLGC_MAX: AtomicU64 = AtomicU64::new(0);
static P_EDENGC_NS: AtomicU64 = AtomicU64::new(0);
static P_EDENGC_N: AtomicU64 = AtomicU64::new(0);
static P_EDENGC_MAX: AtomicU64 = AtomicU64::new(0);
static P_TEARDOWN_NS: AtomicU64 = AtomicU64::new(0);
static P_TEARDOWN_N: AtomicU64 = AtomicU64::new(0);
static P_WORLD_NS: AtomicU64 = AtomicU64::new(0);
static P_WORLD_N: AtomicU64 = AtomicU64::new(0);
static P_PRELUDE_NS: AtomicU64 = AtomicU64::new(0);
static P_PRELUDE_N: AtomicU64 = AtomicU64::new(0);

// KYVELIX-WKA25: per-call marshalling attribution for the JSC host-fn lane.
//
// The JSC profiler already split eval from host-call wall time, but a host
// call is three different costs: (a) converting the JS arguments into seam
// handles, (b) the closure itself, (c) converting the closure's JSON reply
// back into a JS value. A page that makes tens of thousands of DOM calls
// pays (a)+(c) every time, so they are counted separately here — the JSC
// counterpart of the QuickJS W470A `args=` / `json=` counters — together
// with a per-host-fn table so the dominant binding can be named.
//
// All of it is gated on `KYVELIX_JSC_PROFILE=1`; when the profiler is off
// every hook is one `OnceLock` bool load (the `Instant::now` pair is only
// taken when `t.is_some()`).
static P_HOST_JSON_NS: AtomicU64 = AtomicU64::new(0);
static P_HOST_ARGS_NS: AtomicU64 = AtomicU64::new(0);

fn host_name_stats() -> &'static Mutex<HashMap<Arc<str>, (u64, u64)>> {
    static S: OnceLock<Mutex<HashMap<Arc<str>, (u64, u64)>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Record one host call's wall time under its name (count, ns).
fn host_name_record(name: &str, ns: u64) {
    if !prof_enabled() {
        return;
    }
    if let Ok(mut g) = host_name_stats().lock() {
        let e = g.entry(Arc::from(name)).or_insert((0, 0));
        e.0 += 1;
        e.1 += ns;
    }
}

#[inline]
fn prof_add(sum: &AtomicU64, n: &AtomicU64, max: Option<&AtomicU64>, ns: u64) {
    sum.fetch_add(ns, Ordering::Relaxed);
    n.fetch_add(1, Ordering::Relaxed);
    if let Some(m) = max {
        m.fetch_max(ns, Ordering::Relaxed);
    }
}

fn prof_start_monitor() {
    if !prof_enabled() || PROF_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("jsc-prof".to_string())
        .spawn(|| {
            let t0 = Instant::now();
            let mut prev = [0u64; 12];
            loop {
                std::thread::sleep(Duration::from_secs(1));
                let cur = [
                    P_EVAL_NS.load(Ordering::Relaxed),
                    P_EVAL_N.load(Ordering::Relaxed),
                    P_HOST_NS.load(Ordering::Relaxed),
                    P_HOST_N.load(Ordering::Relaxed),
                    P_FULLGC_NS.load(Ordering::Relaxed),
                    P_FULLGC_N.load(Ordering::Relaxed),
                    P_EDENGC_NS.load(Ordering::Relaxed),
                    P_EDENGC_N.load(Ordering::Relaxed),
                    P_TEARDOWN_NS.load(Ordering::Relaxed),
                    P_TEARDOWN_N.load(Ordering::Relaxed),
                    P_WORLD_NS.load(Ordering::Relaxed),
                    P_WORLD_N.load(Ordering::Relaxed),
                ];
                let d = |i: usize| cur[i].saturating_sub(prev[i]);
                let ms = |ns: u64| ns as f64 / 1e6;
                let groups = group_live_counts();
                eprintln!(
                    "[JSCPROF] t={:.1}s live={} groups={:?} eval={}n/{:.0}ms(max{:.0}) host={}n/{:.0}ms(max{:.0}) fullgc={}n/{:.0}ms(max{:.0}) edengc={}n/{:.0}ms(max{:.0}) teardown={}n/{:.0}ms world={}n/{:.0}ms prelude={}n/{:.0}ms",
                    t0.elapsed().as_secs_f64(),
                    live_context_count(),
                    groups,
                    d(1), ms(d(0)), P_EVAL_MAX.load(Ordering::Relaxed) as f64 / 1e6,
                    d(3), ms(d(2)), P_HOST_MAX.load(Ordering::Relaxed) as f64 / 1e6,
                    d(5), ms(d(4)), P_FULLGC_MAX.load(Ordering::Relaxed) as f64 / 1e6,
                    d(7), ms(d(6)), P_EDENGC_MAX.load(Ordering::Relaxed) as f64 / 1e6,
                    d(9), ms(d(8)),
                    d(11), ms(d(10)),
                    P_PRELUDE_N.load(Ordering::Relaxed), ms(P_PRELUDE_NS.load(Ordering::Relaxed)),
                );
                // KYVELIX-WKA25: marshalling split + the hot host fns.
                let mut top = String::new();
                if let Ok(g) = host_name_stats().lock() {
                    let mut v: Vec<(&Arc<str>, &(u64, u64))> = g.iter().collect();
                    v.sort_by(|a, b| b.1 .1.cmp(&a.1 .1));
                    for (name, (calls, ns)) in v.into_iter().take(8) {
                        top.push_str(&format!(" {}={}c/{:.0}ms", name, calls, ms(*ns)));
                    }
                }
                eprintln!(
                    "[JSCPROF-MARSHAL] args={:.0}ms json={:.0}ms | top:{top}",
                    ms(P_HOST_ARGS_NS.load(Ordering::Relaxed)),
                    ms(P_HOST_JSON_NS.load(Ordering::Relaxed)),
                );
                prev = cur;
            }
        });
}

const HOST_FN_CACHE_SLOTS: usize = 64;

thread_local! {
    /// Direct-mapped cache: (generation, function_ptr, HostFnData ptr).
    /// Avoids the ~300 ns `JSObjectGetProperty` marker lookup on repeated
    /// calls to the same host function (the common loop case).
    static HOST_FN_CACHE: std::cell::Cell<[(u64, usize, usize); HOST_FN_CACHE_SLOTS]> =
        const { std::cell::Cell::new([(0, 0, 0); HOST_FN_CACHE_SLOTS]) };
}

#[inline]
fn host_fn_cache_get(function: ffi::JSObjectRef, gen: u64) -> *const HostFnData {
    let fptr = function as usize;
    let slot = (fptr >> 4) & (HOST_FN_CACHE_SLOTS - 1);
    HOST_FN_CACHE.with(|c| {
        let arr = c.get();
        let (g, fp, dp) = arr[slot];
        if g == gen && fp == fptr && dp != 0 {
            dp as *const HostFnData
        } else {
            std::ptr::null()
        }
    })
}

#[inline]
fn host_fn_cache_put(function: ffi::JSObjectRef, gen: u64, data: *const HostFnData) {
    let fptr = function as usize;
    let slot = (fptr >> 4) & (HOST_FN_CACHE_SLOTS - 1);
    HOST_FN_CACHE.with(|c| {
        let mut arr = c.get();
        arr[slot] = (gen, fptr, data as usize);
        c.set(arr);
    });
}

/// Maximum object-walk depth for [`JsValueHandle::to_json`], mirroring the
/// QuickJS backend's `MAX_JSON_DEPTH`.
const MAX_JSON_DEPTH: u32 = 4;

/// Maximum array elements serialized by [`JsValueHandle::to_json`],
/// mirroring the QuickJS backend's 10_000-element cap (KYVELIX-W669A).
const MAX_JSON_ARRAY_ITEMS: usize = 10_000;

// -------------------------------------------------------------------
// Global context registry (the C trampolines' routing table).
// -------------------------------------------------------------------

/// Engine-agnostic JSON-returning host function (the `register_fn` shape).
type JsonHostFn = dyn Fn(&mut dyn JsContextHandle, &[Box<dyn JsValueHandle>]) -> Result<serde_json::Value, String>
    + Send
    + Sync
    + 'static;

/// Engine-agnostic live-JS-returning host function (the `register_fn_js`
/// shape — the cross-realm handoff primitive).
type LiveHostFn = dyn Fn(
        &mut dyn JsContextHandle,
        &[Box<dyn JsValueHandle>],
    ) -> Result<Box<dyn JsValueHandle>, String>
    + Send
    + Sync
    + 'static;

/// One registered host function, in either of the two seam flavours.
enum HostFnEntry {
    Json(Arc<JsonHostFn>),
    Live(Arc<LiveHostFn>),
}

/// Live contexts, keyed by the raw `JSContextRef` pointer.
///
/// The C trampolines (host functions, execution-time limit) receive only
/// raw handles, so they recover the owning [`JscShared`] through this map.
/// Entries are `Weak`: a context removes itself on drop, and a pointer
/// recycled by a later context cannot alias a stale entry because the old
/// entry is gone by then.
static CONTEXTS: LazyLock<Mutex<HashMap<usize, Weak<JscShared>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Process-wide shared JSContextGroup (KYVELIX-W370A).
///
/// All JSC runtimes (and thus all tabs) share a single context group so
/// that builtins, VM heap, and allocator arenas are shared across worlds.
/// This reduces per-tab RSS from ~42 MB to <20 MB by avoiding duplicate
/// VM initialization per tab.
///
/// KYVELIX-W383A: the shared group is now behind an **environment
/// rollback switch**, because a group is also a single VM lock and a
/// single GC heap: one tab's teardown collection or long eval can stall
/// every other tab. Default ON (the W370A behaviour); set
/// [`SHARED_GROUP_ENV`] to a falsey value to give every runtime its own
/// group (the W303A behaviour) without a rebuild.
static SHARED_GROUP: OnceLock<Arc<JscGroup>> = OnceLock::new();

/// KYVELIX-W383A — env rollback switch for the process-wide group.
/// `KYVELIX_JSC_SHARED_GROUP=0` gives each runtime its own
/// `JSContextGroup` (full per-tab VM isolation, the pre-W370A behaviour).
pub const SHARED_GROUP_ENV: &str = "KYVELIX_JSC_SHARED_GROUP";

/// Is the process-wide shared context group enabled? (default on)
fn shared_group_enabled() -> bool {
    match std::env::var_os(SHARED_GROUP_ENV) {
        None => true,
        Some(value) => {
            let value = value.to_string_lossy();
            !(value.is_empty()
                || value == "0"
                || value.eq_ignore_ascii_case("false")
                || value.eq_ignore_ascii_case("off")
                || value.eq_ignore_ascii_case("no"))
        }
    }
}

/// KYVELIX-W454A — optional pool of context groups.
///
/// A JSC context group is a single VM lock and a single GC heap: with one
/// shared group, 100 concurrent tabs serialize on the lock and every GC
/// scans the whole fleet heap (soak per-tab nav time grows 89→501 ms over
/// 20 tabs). `KYVELIX_JSC_GROUP_POOL=N` (N >= 2) spreads runtimes across N
/// groups (least-loaded) so up to N tabs execute/collect in parallel; each
/// group compiles the prelude once (JSScript cache is per group). Default
/// 6 (W461A: 100-tab live example.com pool6 8.11 jobs/s 1486 MB vs pool4
/// 4.22 jobs/s 1306 MB; soak100 pool6 34.7 s/1265 MB vs pool4 41.3 s/1158 MB);
/// `KYVELIX_JSC_GROUP_POOL=N` overrides, `=1` restores the W370A/W383A
/// single shared group.
pub const GROUP_POOL_ENV: &str = "KYVELIX_JSC_GROUP_POOL";

fn group_pool_size() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| match std::env::var_os(GROUP_POOL_ENV) {
        Some(v) => v
            .to_string_lossy()
            .parse::<usize>()
            .ok()
            .filter(|&n| n >= 1)
            .unwrap_or(6),
        None => 6,
    })
}

/// KYVELIX-W477A: pool slots are created lazily on first use. A single-tab
/// process only ever creates one `JSContextGroup` (the other slots stay
/// empty), so first-world startup/RSS no longer pays for the whole pool;
/// multi-tab processes still spread across up to `group_pool_size()` groups.
static GROUP_POOL: OnceLock<Vec<OnceLock<Arc<JscGroup>>>> = OnceLock::new();
static GROUP_NEXT: AtomicUsize = AtomicUsize::new(0);

/// Get the process-wide shared JSContextGroup (or the next group of the
/// optional pool), or a fresh per-runtime group when the W383A rollback
/// switch is set.
fn shared_group() -> Arc<JscGroup> {
    prof_start_monitor();
    if !shared_group_enabled() {
        return Arc::new(JscGroup::new());
    }
    let n = group_pool_size();
    if n <= 1 {
        return SHARED_GROUP
            .get_or_init(|| Arc::new(JscGroup::new()))
            .clone();
    }
    let pool = GROUP_POOL.get_or_init(|| (0..n).map(|_| OnceLock::new()).collect());
    // KYVELIX-W461A: least-loaded assignment (round-robin tie-break) instead
    // of pure round-robin. With tabs opening/closing over time, round-robin
    // can leave one group with many more live worlds than another; picking
    // the group with the fewest live contexts keeps the per-group GC heap
    // and VM-lock queue balanced. Uncreated slots count as 0 live, so the
    // first N tabs each create one group (lazy pool growth).
    let start = GROUP_NEXT.fetch_add(1, Ordering::Relaxed);
    let live_of = |slot: &OnceLock<Arc<JscGroup>>| {
        slot.get()
            .map(|g| g.live.load(Ordering::Relaxed))
            .unwrap_or(0)
    };
    let mut best = start % pool.len();
    let mut best_live = live_of(&pool[best]);
    for i in 1..pool.len() {
        let idx = (start + i) % pool.len();
        let live = live_of(&pool[idx]);
        if live < best_live {
            best = idx;
            best_live = live;
        }
    }
    pool[best].get_or_init(|| Arc::new(JscGroup::new())).clone()
}

/// KYVELIX-W461A — live context count per pool group (diagnostic/tests).
/// Empty when the pool is not in use (single shared group or rollback mode).
/// KYVELIX-W477A: uncreated lazy slots report 0.
pub fn group_live_counts() -> Vec<usize> {
    match GROUP_POOL.get() {
        Some(pool) => pool
            .iter()
            .map(|slot| {
                slot.get()
                    .map(|g| g.live.load(Ordering::Relaxed))
                    .unwrap_or(0)
            })
            .collect(),
        None => Vec::new(),
    }
}

/// KYVELIX-W461A — configured pool size (diagnostic/tests).
pub fn group_pool_len() -> usize {
    if !shared_group_enabled() {
        return 0;
    }
    group_pool_size()
}

/// KYVELIX-W361A: process-wide sequence for lazy-unit host-fn names and
/// registry flag keys, so a retry after a rolled-back install can never
/// alias the previous attempt's flag (a stale flag would make every getter
/// of the new install answer `undefined`).
static LAZY_UNIT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// KYVELIX-W361A: smallest initializer size that takes the lazy-unit path
/// (see [`JscContext::install_lazy_prelude_unit`]). Below it the
/// per-assignment getter path is cheaper and is the tested one; the real
/// dom prelude's monolithic initializer is ~4 MB.
const LAZY_UNIT_MIN_INITIALIZER: usize = 32_768;

/// Look up the live context state behind a raw `JSContextRef`.
fn context_for(ctx: ffi::JSContextRef) -> Option<Arc<JscShared>> {
    let key = ctx as usize;
    // Lock scope kept tight: upgrade and return.
    CONTEXTS.lock().unwrap().get(&key).and_then(Weak::upgrade)
}

// -------------------------------------------------------------------
// Engine
// -------------------------------------------------------------------

/// JSC engine implementation.
///
/// Constructing it runs a one-shot smoke evaluation (create a context,
/// evaluate `1 + 1`, check the result) so a broken system library fails
/// at engine construction — and therefore at the selector's availability
/// gate — instead of on a page's first script.
#[derive(Debug, Default)]
pub struct JscEngine;

impl JscEngine {
    /// Create the engine.
    ///
    /// The JavaScriptCore VM is **not** initialized here: no context group
    /// and no heap are allocated at construction time. VM init (one shared
    /// `JscGroup` per runtime, via `JSContextGroupCreate`) is deferred to
    /// the first [`JsEngine::new_runtime`] / [`JscRuntime::new_context_concrete`],
    /// so a process that never runs JS — e.g. the bench-gate blank-tab RSS
    /// measurement, which boots and idles with no page loaded — pays no JSC
    /// heap cost at idle. JSC's bmalloc allocator retains the heap of any
    /// VM that *is* created and does not return it to the OS, so creating a
    /// throwaway smoke-eval VM at boot was the dominant idle-RSS contributor.
    ///
    /// Construction cannot fail: the system `libjavascriptcoregtk-4.1` is
    /// probed at build time (pkg-config discovery, version-gated) and loaded
    /// by [`ffi::dl`] on the first runtime creation (KYVELIX-W439A); the
    /// first context creation reports any runtime failure through
    /// `JsError::Engine`.
    pub fn new() -> Result<Self, JsError> {
        Ok(Self)
    }

    /// Is the native JavaScriptCore backend available?
    ///
    /// `true` whenever the `backend-jsc` feature is compiled in and the
    /// linked system `libjavascriptcoregtk-4.1` is present (verified at
    /// build time by `build.rs`). This reports backend availability, not
    /// whether a VM has been created yet — the VM is initialized lazily on
    /// first [`JsEngine::new_runtime`].
    pub fn is_initialized(&self) -> bool {
        // KYVELIX-C9: the library is `dlopen`'d lazily (W439A), so "compiled
        // in" does not imply "present on this host". A cached load failure is
        // authoritative; before the first attempt this stays optimistic and
        // the world-build seam refuses the engine if it turns out missing.
        ffi::dl::load_error().is_none()
    }

    /// KYVELIX-C10: may this backend be handed a page whose text depends on
    /// its own JavaScript?
    ///
    /// C6/C9 measured that a page's script does not reach the extracted text
    /// on a JSC route (`escalating-shell.html` 22 → 1 char, `example.com`
    /// 917 → 158 chars, `f1.html` 745 → 121 chars on this artifact), so JSC is
    /// **off for page-script work by default**: `auto`, `--js-backend jsc` and
    /// any `jsc` map rule resolve to the always-built QuickJS engine until a
    /// 14-fixture + 13-site parity run is green on the build in hand.
    /// `KYVELIX_JSC_PAGE_SCRIPT=1` re-enables it for such a build.
    ///
    /// Same predicate as [`crate::selector::jsc_page_script_capable`], which
    /// the CDP routing hook enforces.
    pub fn page_script_capable() -> bool {
        crate::selector::jsc_page_script_capable()
    }

    /// The human-readable reason the backend is unavailable. Only
    /// reachable when the feature is off (then the engine does not exist
    /// at all), so this is a constant.
    pub fn unavailable_reason() -> &'static str {
        "jsc backend not compiled in this build (enable the 'backend-jsc' feature; it links the system javascriptcoregtk-4.1)"
    }
}

impl JsEngine for JscEngine {
    fn name(&self) -> &'static str {
        "jsc"
    }

    fn new_runtime(&self, options: RuntimeOptions) -> Result<Box<dyn JsRuntimeHandle>, JsError> {
        // KYVELIX-W439A: the system JSC library is dlopen'd here (on first
        // JSC runtime creation) rather than linked via DT_NEEDED, so
        // QuickJS-only processes never pay the ~5.7 ms loader + ~8.8 MB RSS
        // of mapping JSC/ICU/GLib. A missing library is a clean error that
        // the selector can fall back from instead of a pre-main crash.
        ffi::dl::ensure_loaded().map_err(JsError::Engine)?;
        // JSC has no runtime/context split to configure here: every
        // context is its own global context, and every context this
        // runtime creates shares one context group (see `JscRuntime`).
        //
        // KYVELIX-WKA22: two bounds, because two different quantities matter:
        // the BURST budget (`KYVELIX_JS_MEMORY_LIMIT_MB`, 1536 MiB) catches a
        // runaway that allocates inside one evaluation — the hostile signal,
        // bounded well under 2 GB; and the LIFETIME ceiling
        // (`KYVELIX_JSC_MEMORY_LIFETIME_MB`, 2048 MiB) catches a page that
        // trickles allocations across many evals, which must be above the
        // engine's legitimate frame-heavy worst case (a 105-realm fixture
        // measured 1.73 GiB of growth, WKA22). An explicit
        // `RuntimeOptions::memory_limit` is enforced exactly as given.
        // Escape hatch for the whole guard: `KYVELIX_JS_MEMORY_GUARD_JSC=0`.
        let (mem_limit, life_limit) = match options.memory_limit {
            Some(bytes) => (bytes as u64, bytes as u64),
            None if crate::mem_guard::jsc_guard_enabled() => {
                let burst = crate::runtime::engine_default_memory_limit() as u64;
                (burst, crate::mem_guard::jsc_lifetime_budget(burst))
            }
            None => (0, 0),
        };
        if mem_limit > 0 {
            crate::mem_guard::note_limit("jsc", mem_limit as usize);
            if life_limit != mem_limit {
                crate::mem_guard::note_lifetime_limit(life_limit as usize);
            }
        }
        Ok(Box::new(JscRuntime::with_limits(mem_limit, life_limit)))
    }

    fn supports(&self, feature: EngineFeature) -> bool {
        match feature {
            // JSC has a WASM engine, but this backend does not wire it
            // through the seam yet — the wasmtime bridge is
            // QuickJS-specific (crates/jsrt/src/wasm.rs).
            EngineFeature::Wasm => false,
            EngineFeature::NodeApi => false,
            EngineFeature::Inspector => false,
            // JSC supports SharedArrayBuffer natively.
            EngineFeature::SharedArrayBuffer => true,
            EngineFeature::BigInt => true,
            EngineFeature::TopLevelAwait => true,
        }
    }

    fn create_event_loop(&self) -> Box<dyn JsEventLoop> {
        Box::new(JscEventLoop::new())
    }

    fn create_web_api_registry(&self) -> Box<dyn WebApiRegistry> {
        Box::new(JscWebApiRegistry)
    }

    fn compile_prelude(
        &self,
        ctx: &mut dyn JsContextHandle,
        source: &str,
        filename: &str,
    ) -> Option<Box<dyn PreludeBytecode>> {
        // KYVELIX-WKA37: `KYVELIX_PRELUDE_CACHE=0` now means "do not reuse a
        // compiled script", NOT "install through a different code path". A
        // source-backed prelude is returned so `install_prelude` still funnels
        // through the one watchdog-protected install; before this the cache-off
        // world was installed by a bare `eval_and_run_jobs` and the two worlds
        // were only *approximately* identical (they differed exactly in the
        // watchdog behaviour this wave fixes).
        if !jsc_prelude_cache_enabled() {
            let (key, effective) = resolve_prelude_source(source);
            let src = effective.as_deref().unwrap_or(source);
            let prelude = JscPreludeBytecode::from_source(key, src.to_string(), filename);
            return Some(Box::new(JscPreludeBytecodeWrapper(Arc::new(prelude))));
        }
        jsc_compile_prelude(ctx, source, filename)
    }

    fn install_prelude(
        &self,
        ctx: &mut dyn JsContextHandle,
        bytecode: &dyn PreludeBytecode,
        source: &str,
    ) -> Result<InstallMode, String> {
        // KYVELIX-WKA81 (memory, 100-tab soak) — the **main world** installs
        // the group-cached compiled `JSScriptRef`; only nested realms (and
        // cache-off worlds, see below) evaluate the source.
        //
        // WKA37 made *every* world evaluate the prelude from source here. The
        // defect it fixed is one level down: the `<iframe>` realm bootstrap
        // re-enters the engine from the `__kyvelix_create_frame_context` host
        // fn, and *that* nested install must not use `JSScriptEvaluate` (this
        // JSC build raises the VM termination sentinel for a re-entrant engine
        // call, leaving the realm with a partial prelude — `__kyDocBaseURL`
        // missing ⇒ live `baseURI` ⇒ WPT `Document-base-url-not-live` 3/3
        // Regression). That protection is unchanged and lives in
        // `JscPreludeBytecode::evaluate_script_inner` (`ENGINE_DEPTH > 0` ⇒
        // `eval_inner`, the byte-identical cache-off route, after
        // `consume_pending_termination`, with a source retry if a compiled
        // script is ever refused), so restoring the compiled route for the
        // top-level world keeps WKA37's behaviour guarantee intact.
        //
        // Why it matters (WKA80 → WKA81 bisect, one 100-tab JSC soak per arm,
        // `systemd-run` 4 G scope, run alone): `eval_and_run_jobs(src)` makes
        // **every world compile the 4.3 MB dom prelude from source** (source
        // text + unlinked code + baseline JIT) — ~+8 MB per tab, +66 % on the
        // §12 soak. A/B over the exact CI snapshot that introduced it:
        // `d44ae48` (compiled route) **1,361.6 MB PASS** → `dec477a` (source
        // route) **2,182.6 MB FAIL**, and that commit's only engine-path
        // change is this call. The guard is *not* the cost:
        // `KYVELIX_JS_MEMORY_GUARD_JSC=0` 2,185.5 MB and
        // `KYVELIX_JSC_GUARD_LAYERS=none` 2,186.9 MB vs control 2,189.2 MB.
        // `JSScriptEvaluate` on the cached script shares **one** compiled
        // prelude per VM group (`KYVELIX_JSC_GROUP_POOL`, 6) instead of one
        // per world (100 tabs).
        //
        // `KYVELIX_JSC_PRELUDE_SOURCE_INSTALL=1` restores the WKA37
        // always-source route for every world (A/B knob and rollback), and a
        // **nested** install (the `<iframe>` realm bootstrap, reached from a
        // host fn) always takes that route — see `ENGINE_DEPTH`.
        if !jsc_prelude_source_install() && engine_depth() == 0 {
            // `jsc_install_prelude` resolves the effective (fp-fix /
            // compat-trimmed) source itself, so the compiled route installs
            // exactly the source a cache-off world would evaluate, and
            // `JscPreludeBytecode::install_armed` runs it with the same entry
            // semantics as the source route (armed realm budget, no group
            // timeout manipulation).
            let mode = jsc_install_prelude(ctx, bytecode, source)?;
            crate::engine_extras::run_fixups(ctx);
            return Ok(mode);
        }
        // ---- KYVELIX-WKA81 rollback route (`KYVELIX_JSC_PRELUDE_SOURCE_INSTALL=1`)
        //
        // KYVELIX-WKA37: **one** install route for every cache state and every
        // realm — the source evaluation that `KYVELIX_PRELUDE_CACHE=0` has
        // always used. Measured on the artifact: with the compiled
        // `JSScriptRef` route the WPT `Document-base-url-not-live` page is 3/3
        // Regression, and the cached route additionally leaves the
        // `about:srcdoc` realm bootstrap spinning (47 s, job-pump cut) once
        // the *main* world used it; with this route the same page is 3/3 Pass
        // in BOTH cache modes (5.1 s). This JSC build refuses an engine call
        // that evaluates the prelude from inside a host fn (the `<iframe>`
        // realm bootstrap) with the VM termination sentinel
        // (`JavaScript execution terminated.`), which is not a page error —
        // so a realm could be left with a partial prelude
        // (`__kyDocBaseURL` missing ⇒ `baseURI` live instead of a snapshot).
        // `compile_prelude` still returns the compiled artifact for callers
        // that want it; the install itself is cache-state-independent, which is
        // what makes the two worlds byte-behaviour-identical by construction.
        let _ = bytecode;
        let (_, effective) = resolve_prelude_source(source);
        let src = effective.as_deref().unwrap_or(source);
        // KYVELIX-WKA64 (WKA66 handoff) — MEASURED NEGATIVE RESULT, do not
        // "fix" this again without new evidence: routing this install through
        // the WKA37 watchdog-suspended route
        // (`JscPreludeBytecode::install` / `JscContext::install_trusted`) makes
        // the nested `<iframe>` realm install **worse**, not better. Measured
        // on artifact `7ae73543` (JSC, guard on AND `KYVELIX_JSC_GUARD_LAYERS=none`),
        // `Document-characterSet-normalization-1/-2`: `split dom-prelude
        // install failed: Interrupted` on **6/6** reps and the test fails at
        // ~46 s (a *different* charset label each run), versus **2/6** reps and
        // the pre-existing 112–141 s failure without the suspension. The
        // suspended route clears the group execution-time limit while a
        // PARENT realm's eval is still on the stack, and a watchdog tick that
        // was already in flight then lands on the installing realm and leaves
        // the VM termination pending; the source eval after it inherits
        // `JavaScript execution terminated.` ⇒ `Interrupted` ⇒ cdp falls back
        // to the full prelude on top of a partially installed one (the mixed
        // encoding-table state that fails a random label subtest).
        // `eval_and_run_jobs` keeps the realm's own 30 s budget armed and lets
        // the group timer stay coherent, which is strictly safer here.
        let mode = ctx
            .eval_and_run_jobs(src, "prelude")
            .map(|_| InstallMode::Direct)
            .map_err(|e| e.to_string())?;
        crate::engine_extras::run_fixups(ctx);
        Ok(mode)
    }

    fn prelude_cache_enabled(&self) -> bool {
        jsc_prelude_cache_enabled()
    }

    fn prelude_cache_stats(&self) -> Option<PreludeCacheStats> {
        jsc_prelude_cache_stats()
    }
}

// -------------------------------------------------------------------
// Runtime
// -------------------------------------------------------------------

/// JSC runtime: a factory of global contexts that **share one context
/// group** (KYVELIX-W303A).
///
/// Every context this runtime creates lives in a single [`JscGroup`], so
/// they share one VM, heap and set of builtins — WebKit's own
/// architecture. Measured against `libjavascriptcoregtk-4.1` 2.52.6 this
/// roughly halves the marginal per-world cost (a second world costs
/// ~12 MB with preludes instead of ~23 MB): the shared allocator arenas
/// let one world's parse garbage serve the next, and the builtins are
/// compiled once. The single first world is *not* cheaper (creating the
/// group itself costs ~5 MB), so this is a multi-world (iframe realm)
/// win, not a first-world one.
///
/// Sharing a group also shares the execution-time limit, which is **per
/// group** in the C API. The limit is therefore armed by *refcount* (see
/// [`JscGroup`]): it stays armed while any context in the group needs it
/// (a deadline or a poll handler), and the interrupt trampoline still
/// routes by context pointer and consults each context's own deadline —
/// so one world's `clear` can never disarm another's deadline, and a
/// deadline only ever terminates the world that set it.
///
/// The runtime keeps weak references to the contexts it created so
/// [`JsRuntimeHandle::set_interrupt_handler`] can fan one engine-agnostic
/// handler out to all of them.
pub struct JscRuntime {
    /// Contexts this runtime created (weak — the handles own them).
    contexts: Mutex<Vec<Weak<JscShared>>>,
    /// The engine-agnostic interrupt handler, fanned out to every live
    /// context (and to contexts created later).
    interrupt: Mutex<Option<Arc<dyn Fn() -> bool + Send + Sync>>>,
    /// The one context group shared by every context this runtime
    /// creates. Held by the runtime *and* by each live context (through
    /// its [`JscShared`]), so the raw group outlives every context and is
    /// released exactly once when the runtime and all its worlds are
    /// gone.
    group: Arc<JscGroup>,
    /// KYVELIX-WKA13: this runtime's per-page memory budget in bytes
    /// (`0` = unlimited). Enforced by [`JscShared`] (see
    /// `crate::mem_guard`).
    memory_limit: u64,
    /// KYVELIX-WKA22: this runtime's lifetime ceiling in bytes — the budget
    /// of *total* page growth (many evals / many frame realms), as opposed to
    /// `memory_limit`'s per-eval burst budget. `0` = unlimited.
    memory_lifetime_limit: u64,
}

impl Default for JscRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl JscRuntime {
    pub fn new() -> Self {
        Self::with_memory_limit(0)
    }

    /// KYVELIX-WKA13: a runtime whose page budget is `memory_limit` bytes
    /// (`0` = unlimited).
    /// KYVELIX-WKA13: a runtime whose page budget is `memory_limit` bytes
    /// (`0` = unlimited). WKA22: the lifetime ceiling equals the budget.
    pub fn with_memory_limit(memory_limit: u64) -> Self {
        Self::with_limits(memory_limit, memory_limit)
    }

    /// KYVELIX-WKA22: a runtime with a per-eval burst budget and a larger
    /// lifetime ceiling (see `crate::mem_guard`).
    pub fn with_limits(memory_limit: u64, memory_lifetime_limit: u64) -> Self {
        prof_start_monitor();
        Self {
            contexts: Mutex::new(Vec::new()),
            interrupt: Mutex::new(None::<Arc<dyn Fn() -> bool + Send + Sync>>),
            group: shared_group(),
            memory_limit,
            memory_lifetime_limit,
        }
    }

    /// Fan the current interrupt handler out to every live context.
    fn fan_out_interrupt(&self) {
        let handler = self.interrupt.lock().unwrap().clone();
        let mut contexts = self.contexts.lock().unwrap();
        // Prune dead weak references while walking.
        contexts.retain(|weak| match weak.upgrade() {
            Some(shared) => {
                shared.set_poll_handler(handler.clone());
                true
            }
            None => false,
        });
    }
}

// SAFETY: a JSC context is used from one thread at a time; the trait
// objects must be Send/Sync for the host's per-tab lanes.
unsafe impl Send for JscRuntime {}
unsafe impl Sync for JscRuntime {}

impl JsRuntimeHandle for JscRuntime {
    fn new_context(&self) -> Result<Box<dyn JsContextHandle>, JsError> {
        self.new_context_concrete()
            .map(|c| Box::new(c) as Box<dyn JsContextHandle>)
    }

    fn set_interrupt_handler(&self, handler: Box<dyn Fn() -> bool + Send + Sync>) {
        *self.interrupt.lock().unwrap() = Some(Arc::from(handler));
        self.fan_out_interrupt();
    }

    // KYVELIX-W745A: the seam's `heap_bytes` used to keep the `None`
    // default ("the JSC C API exposes no heap-size query"). It does:
    // `JSGetMemoryUsageStatistics` is exported by the linked 4.1 library
    // and `JscContext::heap_stats` has used it since W389A/W404A. Without
    // it, `[MEMDBG] commit-end js_heap=` printed **0 KB for every JSC
    // world**, which is what hid the JSC per-world floor for forty waves:
    // only RSS moved, so nobody could tell a rooted leak from allocator
    // slack. Report the live heap of any live context of this runtime.
    //
    // KYVELIX-W755A: report the LARGEST live heap of this runtime's contexts
    // (the group heap is shared, so any live context answers, but a world
    // created a microsecond ago may not have published yet), and `None` — not
    // 0 — when the library cannot report bytes.
    fn heap_bytes(&self) -> Option<u64> {
        let contexts = match self.contexts.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let live: Vec<Arc<JscShared>> = contexts.iter().filter_map(Weak::upgrade).collect();
        drop(contexts);
        let mut best: Option<u64> = None;
        for shared in live {
            if let Some(bytes) = shared.heap_size_bytes() {
                best = Some(best.map_or(bytes, |b| b.max(bytes)));
            }
        }
        best
    }
}

impl JscRuntime {
    /// Create a new context and return the concrete `JscContext` type,
    /// allowing callers to use JSC-specific methods (e.g.
    /// [`JscContext::install_lazy_global`]) without downcasting through the
    /// trait object.
    ///
    /// The context shares this runtime's context group (see [`JscGroup`]),
    /// so builtins and the VM are shared across worlds.
    pub fn new_context_concrete(&self) -> Result<JscContext, JsError> {
        let t = if prof_enabled() {
            Some(Instant::now())
        } else {
            None
        };
        // SAFETY: creating a global context in the runtime's shared group
        // allocates a fresh context; the resulting pointer is owned by the
        // `JscShared` we wrap it in and released in its `Drop`. The group
        // outlives the context because both the runtime and the `JscShared`
        // hold an `Arc<JscGroup>`.
        let raw =
            unsafe { ffi::JSGlobalContextCreateInGroup(self.group.raw(), std::ptr::null_mut()) };
        if raw.is_null() {
            return Err(JsError::Engine(
                "jsc: JSGlobalContextCreateInGroup returned null".to_string(),
            ));
        }
        let shared = Arc::new(JscShared::new(
            raw,
            self.group.clone(),
            self.memory_limit,
            self.memory_lifetime_limit,
        ));
        if let Some(t) = t {
            prof_add(&P_WORLD_NS, &P_WORLD_N, None, t.elapsed().as_nanos() as u64);
        }
        JscShared::register(&shared);
        {
            // KYVELIX-W404A: drop Weak entries whose worlds have already
            // closed so a long-lived runtime's context list stays bounded by
            // the number of *live* contexts, not by tabs/frames ever created.
            let mut contexts = self.contexts.lock().unwrap();
            contexts.retain(|weak| weak.strong_count() > 0);
            contexts.push(Arc::downgrade(&shared));
        }
        // A handler installed before this context existed applies to it too.
        let handler = self.interrupt.lock().unwrap().clone();
        shared.set_poll_handler(handler);
        let ctx = JscContext { shared };
        // KYVELIX-W755A: engine-level web-surface extras (performance /
        // console / Intl), installed before any consumer prelude so no
        // prelude captures a wrong `performance` or a partial console.
        // JSC ships no `performance` at all and its `Intl` answers with the
        // host zone/locale, so this is where both get the realm's origin and
        // the persona's zone/locale.
        if crate::engine_extras::enabled() {
            let mut install_ctx = JscContext {
                shared: Arc::clone(&ctx.shared),
            };
            crate::engine_extras::install(&mut install_ctx)?;
        }
        Ok(ctx)
    }
}

/// KYVELIX-W761A: RAII guard for a watchdog budget armed by
/// [`JscContext::arm_eval_budget`].
///
/// Restores the previous deadline and re-syncs the group execution-time-limit
/// refcount on every return path (including a host-fn panic unwinding through
/// an eval), so a budget can never leak into a later eval or drain — the same
/// contract `RuntimeInner::DeadlineGuard` gives the QuickJS backend.
struct JscDeadlineGuard<'a> {
    shared: &'a Arc<JscShared>,
    prev: Option<Instant>,
}

impl Drop for JscDeadlineGuard<'_> {
    fn drop(&mut self) {
        *self.shared.deadline.lock().unwrap() = self.prev;
        // Outside the lock: `refresh_limit` reads `deadline` itself.
        self.shared.refresh_limit();
    }
}

/// Throttle for the JSC eval-entry live-heap check: `JSGetMemoryUsageStatistics`
/// walks every live cell, so it is sampled at most twice a second.
const MEMORY_HEAP_CHECK_MS: u64 = 500;

/// KYVELIX-WKA22: per-VM-group cache TTL for the live-heap sample
/// (`JSGetMemoryUsageStatistics`). The number is the **group** heap, so one
/// walk answers for every realm of the page — the WKA13 per-realm walk is
/// what blew the 105-realm WPT fixture's script budget.
const MEMORY_HEAP_SAMPLE_MS: u64 = 500;

/// KYVELIX-WKA22: TTL for the process-RSS sample taken at an eval's window
/// open (the baseline the watchdog measures the delta from). 5 ms keeps the
/// baseline effectively "now" while a burst of evals shares one `statm` read.
const MEMORY_RSS_BASE_TTL_MS: u64 = 5;

/// KYVELIX-WKA22: TTL for the process-RSS sample read from the watchdog
/// trampoline. The trampoline only fires every `INTERRUPT_QUANTUM_SECS`
/// (50 ms) of CPU, so a 20 ms TTL re-reads exactly once per quantum and lets
/// concurrent worlds share the sample.
const MEMORY_TRAMPOLINE_TTL_MS: u64 = 20;

/// Wall-clock milliseconds since the epoch (throttling only).
fn now_millis() -> u64 {
    crate::mem_guard::epoch_millis()
}

/// KYVELIX-WKA13: RAII guard for one engine call's memory window.
///
/// Restores the nesting depth and disarms the RSS baseline on every return
/// path (including a panic unwinding through an eval), so one page's window
/// can never leak into a later call — the same contract `JscDeadlineGuard`
/// gives the eval budget.
struct JscMemoryWindow<'a> {
    shared: &'a JscShared,
}

impl Drop for JscMemoryWindow<'_> {
    fn drop(&mut self) {
        if self.shared.memory_window.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.shared.memory_rss_base.store(0, Ordering::SeqCst);
            self.shared.refresh_limit();
        }
    }
}

// -------------------------------------------------------------------
// Shared context group
// -------------------------------------------------------------------

/// One `JSContextGroupRef` shared by every context of a [`JscRuntime`],
/// plus the refcount that keeps the group-wide execution-time limit
/// armed exactly while some context needs it.
///
/// The C API's execution-time limit is **per group**, not per context, so
/// with a shared group the arm/clear decision has to be refcounted:
/// `add_armed`/`remove_armed` transition the group limit at the 0↔1
/// boundary, and the interrupt trampoline re-arms it to keep polling.
/// The deadline/poll *decisions* stay per context (the trampoline routes
/// by context pointer), so this refcount only governs the single shared
/// timer — it never lets one world's deadline terminate another.
struct JscGroup {
    /// Owning group pointer (released in `Drop`).
    group: ffi::JSContextGroupRef,
    /// How many contexts in this group currently need the limit armed
    /// (a live deadline or an installed poll handler).
    armed: AtomicUsize,
    /// KYVELIX-W461A: live worlds in this group (least-loaded assignment,
    /// GC strategy selection, teardown batching).
    live: AtomicUsize,
    /// KYVELIX-W461A: explicit `gc()` calls since the last full collection
    /// (multi-world groups use Eden GC and only run a full GC every Nth).
    gc_calls: AtomicUsize,
    /// KYVELIX-W461A: closed worlds since the last teardown full GC.
    closed_since_gc: AtomicUsize,
    /// KYVELIX-WKA22: epoch-millis of the last live-heap sample of this
    /// group's heap (`0` = never sampled).
    heap_sample_ms: AtomicU64,
    /// KYVELIX-WKA22: the last live-heap sample in bytes (`0` = none yet).
    heap_sample_bytes: AtomicU64,
    /// KYVELIX-WKA22: how many times `JSGetMemoryUsageStatistics` was walked
    /// for this group (attribution / log numbering).
    heap_walks: AtomicU64,
}

impl JscGroup {
    fn new() -> Self {
        // SAFETY: allocating a fresh context group; the pointer is owned
        // here and released in `Drop`.
        let group = unsafe { ffi::JSContextGroupCreate() };
        Self {
            group,
            armed: AtomicUsize::new(0),
            live: AtomicUsize::new(0),
            gc_calls: AtomicUsize::new(0),
            closed_since_gc: AtomicUsize::new(0),
            heap_sample_ms: AtomicU64::new(0),
            heap_sample_bytes: AtomicU64::new(0),
            heap_walks: AtomicU64::new(0),
        }
    }

    /// The raw group pointer, for `JSGlobalContextCreateInGroup`.
    fn raw(&self) -> ffi::JSContextGroupRef {
        self.group
    }

    /// A context now needs the limit; arm the group timer if it was idle.
    fn add_armed(&self) {
        if self.armed.fetch_add(1, Ordering::SeqCst) == 0 {
            self.arm_limit(INTERRUPT_QUANTUM_SECS);
        }
    }

    /// A context no longer needs the limit; clear the group timer if this
    /// was the last one.
    fn remove_armed(&self) {
        // `fetch_sub` returns the previous value; 1 → 0 is the boundary.
        if self.armed.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.clear_limit();
        }
    }

    /// Arm the group execution-time limit (the trampoline re-arms it while
    /// execution continues).
    fn arm_limit(&self, secs: f64) {
        if self.group.is_null() {
            return;
        }
        // SAFETY: the group is live for as long as any `Arc<JscGroup>`
        // exists, and the trampoline routes back through the global
        // registry by context pointer.
        unsafe {
            ffi::JSContextGroupSetExecutionTimeLimit(
                self.group,
                secs,
                Some(interrupt_trampoline),
                std::ptr::null_mut(),
            );
        }
    }

    /// Re-arm the group timer for another quantum from the interrupt
    /// trampoline, but only while some context still needs it.
    ///
    /// The refcount check makes a *stray* tick self-correct: a tick that
    /// races a concurrent `remove_armed` (refcount already 0) does not
    /// re-arm, so the timer stops within one quantum instead of looping
    /// forever on a group nobody is watching.
    fn rearm(&self) {
        if self.armed.load(Ordering::SeqCst) > 0 {
            self.arm_limit(INTERRUPT_QUANTUM_SECS);
        }
    }

    fn clear_limit(&self) {
        if self.group.is_null() {
            return;
        }
        // SAFETY: see `arm_limit`.
        unsafe { ffi::JSContextGroupClearExecutionTimeLimit(self.group) };
    }

    /// KYVELIX-WKA22: the group's live-heap size in bytes, **cached** for
    /// `max_age_ms`.
    ///
    /// `JSGetMemoryUsageStatistics` is O(live cells) — it walks every cell to
    /// build `objectTypeCounts` (JSBase.cpp) — and the number it returns is
    /// the **group** heap, identical for every world sharing the group. WKA13
    /// called it once per world (throttled per world), so the 105-realm
    /// `Document-characterSet-normalization` fixture paid 105 walks per
    /// window and blew the W716A script budget. Caching the answer on the
    /// group collapses that to one walk per `max_age_ms` for *all* realms of
    /// the page, and the RSS gate in `JscShared::memory_heap_over_at_entry`
    /// means the walk normally never happens at all.
    fn heap_sample(
        &self,
        ctx: ffi::JSContextRef,
        max_age_ms: u64,
        limit_bytes: u64,
    ) -> Option<u64> {
        let now = crate::mem_guard::epoch_millis();
        let bytes = self.heap_sample_bytes.load(Ordering::Relaxed);
        let at = self.heap_sample_ms.load(Ordering::Relaxed);
        if bytes > 0 && now.saturating_sub(at) <= max_age_ms {
            return Some(bytes);
        }
        let t = crate::mem_guard::log_enabled().then(Instant::now);
        // SAFETY: `ctx` is a live context of this group (the caller passes
        // its own); the statistics object is read synchronously.
        let heap = unsafe { memory_statistics(ctx) }?.bytes_used()?;
        let n = self.heap_walks.fetch_add(1, Ordering::Relaxed) + 1;
        self.heap_sample_bytes.store(heap, Ordering::Relaxed);
        self.heap_sample_ms.store(now, Ordering::Relaxed);
        if let Some(t) = t {
            crate::mem_guard::note_heap_walk(n, t.elapsed().as_nanos() as u64, heap, limit_bytes);
        }
        Some(heap)
    }
}

impl Drop for JscGroup {
    fn drop(&mut self) {
        // SAFETY: this is the owning reference; every context in the group
        // has already been released (each holds an `Arc<JscGroup>` that
        // outlives its `JscShared::drop`), so nothing uses the group now.
        if !self.group.is_null() {
            unsafe { ffi::JSContextGroupRelease(self.group) };
        }
    }
}

// SAFETY: the JSC context group is a VM-wide handle that can be used from
// multiple threads (each with their own JSGlobalContextRef). The C API
// handles internal synchronization; our accesses go through the Arc and
// atomic refcounts, so the raw pointer never races.
unsafe impl Send for JscGroup {}
unsafe impl Sync for JscGroup {}

// -------------------------------------------------------------------
// Shared per-context state
// -------------------------------------------------------------------

/// Per-context state shared by the context handle, its value handles and
/// the C trampolines.
struct JscShared {
    /// Owning global-context pointer (released in `Drop`).
    ctx: ffi::JSGlobalContextRef,
    /// The shared context group (see [`JscGroup`]). Held so the group
    /// outlives this context.
    group: Arc<JscGroup>,
    /// Whether this context currently needs the group limit armed (a live
    /// deadline or an installed poll handler). Makes `refresh_limit`
    /// idempotent so the group refcount stays balanced.
    needs_limit: AtomicBool,
    /// Runtime-level polling interrupt handler (`set_interrupt_handler`).
    poll_handler: Mutex<Option<Arc<dyn Fn() -> bool + Send + Sync>>>,
    /// One-shot eval deadline armed by `eval_with_timeout`.
    deadline: Mutex<Option<Instant>>,
    /// Set by the interrupt trampoline when it let execution terminate
    /// because the eval deadline elapsed (→ `JsError::Timeout`).
    deadline_fired: AtomicBool,
    /// Set by the interrupt trampoline when it let execution terminate
    /// because the polling handler said stop (→ `JsError::Interrupted`).
    abort_fired: AtomicBool,
    /// KYVELIX-WKA37: nesting depth of **trusted, engine-internal** calls
    /// (the prelude install) whose group watchdog is suspended. While it is
    /// non-zero this context never claims the group execution-time limit
    /// (`refresh_limit`), never arms a budget (`arm_eval_budget`) and the
    /// trampoline never terminates it — a prelude install must not be cut
    /// mid-way, because a cut leaves a realm with a partial prelude and (on
    /// JSC) leaves the VM's termination pending, which then poisons the
    /// *next* engine call. See [`JscShared::suspend_watchdog`].
    watchdog_suspended: AtomicUsize,
    /// KYVELIX-WKA13: this world's memory budget in bytes (`0` = off).
    /// Read by the watchdog trampoline and the eval-entry check.
    memory_limit: u64,
    /// KYVELIX-WKA22: this world's lifetime ceiling in bytes — how much the
    /// **whole page** may grow (many evals, many frame realms) before the
    /// eval-entry check marks it over budget. Larger than `memory_limit`
    /// (which bounds one eval's burst); `0` = unlimited.
    memory_lifetime_limit: u64,
    /// KYVELIX-WKA22: which guard layers are active for this world
    /// ([`crate::mem_guard::JSC_LAYERS_ALL`] by default; `KYVELIX_JSC_GUARD_LAYERS`
    /// exists for cost attribution). Resolved once per world so the hot paths
    /// read a plain field instead of an env/`OnceLock`.
    guard_layers: u32,
    /// KYVELIX-WKA13: set by the trampoline when the RSS delta of the
    /// running eval crossed `memory_limit` (→ `InternalError: out of
    /// memory`). Sticky for this context: once the world blew the budget it
    /// is not allowed to run page JS again (a fresh navigation creates a
    /// fresh context).
    memory_oom: AtomicBool,
    /// KYVELIX-WKA13: nesting depth of the current engine call (`0` = no
    /// JS running on this thread). The outermost entry snapshots RSS as the
    /// eval's baseline; nested evals (host-fn re-entry, the job-pump
    /// boundary eval) keep the outer baseline.
    memory_window: AtomicUsize,
    /// KYVELIX-WKA13: RSS (bytes) at the moment the outermost engine call
    /// started; `0` = not armed.
    memory_rss_base: AtomicU64,
    /// KYVELIX-WKA13: epoch-millis of the last live-heap check at eval
    /// entry (throttles the O(live cells) `JSGetMemoryUsageStatistics`
    /// walk to ~2/s).
    memory_heap_checked_ms: AtomicU64,
    /// KYVELIX-WKA13: process RSS when this *world* first ran JS (`0` =
    /// not sampled). The O(live cells) heap walk at eval entry only runs
    /// once RSS has grown by the whole budget over this base — a sound gate
    /// (the JS heap is a subset of RSS), so a page comfortably under its
    /// budget pays **zero** heap walks and frame-heavy pages (105-realm WPT
    /// fixtures) keep their W716A 30 s script budget. Sampling the base is a
    /// plain `statm` read, never a heap walk.
    memory_rss_world_base: AtomicU64,
    /// Host functions registered on this context, keyed by name.
    /// KYVELIX-W477A: `Arc<str>` keys are shared with `pending_lengths`
    /// (one allocation per host fn instead of two).
    host_fns: Mutex<HashMap<Arc<str>, Arc<HostFnEntry>>>,
    /// Host-fn `length` fixes waiting to be flushed as one batched eval at
    /// the next eval boundary (see `flush_pending_lengths`).
    pending_lengths: Mutex<Vec<(Arc<str>, i32)>>,
    /// KYVELIX-W477A: lock-free count of pending length fixes so the common
    /// empty case in `flush_pending_lengths` skips the mutex.
    pending_len_count: AtomicUsize,
}

thread_local! {
    /// KYVELIX-WKA37: nesting depth of engine calls on this thread.
    ///
    /// A prelude install that runs *inside* another engine call — the
    /// `<iframe>` realm bootstrap, which the prelude invokes from the
    /// `__kyvelix_create_frame_context` host fn — must not use the cached
    /// `JSScriptRef` route: this JSC build refuses that re-entrant
    /// `JSScriptEvaluate` with the VM termination sentinel
    /// (`JavaScript execution terminated.`), which is not a page error and
    /// used to abort the realm's install half-way. Nested installs evaluate
    /// the source through `eval_inner` instead — byte-for-byte the
    /// `KYVELIX_PRELUDE_CACHE=0` route.
    static ENGINE_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct EngineDepthGuard;

impl EngineDepthGuard {
    fn enter() -> Self {
        ENGINE_DEPTH.with(|d| d.set(d.get() + 1));
        EngineDepthGuard
    }
}

impl Drop for EngineDepthGuard {
    fn drop(&mut self) {
        ENGINE_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

fn engine_depth() -> usize {
    ENGINE_DEPTH.with(|d| d.get())
}

/// KYVELIX-WKA37: RAII suspension of the group watchdog for one trusted,
/// engine-internal evaluation (see [`JscShared::suspend_watchdog`]).
struct WatchdogSuspend<'a> {
    shared: &'a JscShared,
    prev_deadline: Option<Instant>,
    prev_needs: bool,
}

impl Drop for WatchdogSuspend<'_> {
    fn drop(&mut self) {
        self.shared.watchdog_suspended.fetch_sub(1, Ordering::SeqCst);
        {
            let mut guard = self.shared.deadline.lock().unwrap();
            *guard = self.prev_deadline;
        }
        if self.prev_needs {
            // Re-claim and re-arm (idempotent: `add_armed` arms only on 0→1).
            self.shared.needs_limit.store(true, Ordering::SeqCst);
            self.shared.group.add_armed();
        }
        // Restore the timer for every sibling world that still claims it.
        self.shared.group.rearm();
    }
}

impl JscShared {
    fn new(
        ctx: ffi::JSGlobalContextRef,
        group: Arc<JscGroup>,
        memory_limit: u64,
        memory_lifetime_limit: u64,
    ) -> Self {
        CONTEXT_GEN.fetch_add(1, Ordering::Release);
        group.live.fetch_add(1, Ordering::Relaxed);
        Self {
            ctx,
            group,
            needs_limit: AtomicBool::new(false),
            poll_handler: Mutex::new(None),
            deadline: Mutex::new(None),
            deadline_fired: AtomicBool::new(false),
            abort_fired: AtomicBool::new(false),
            watchdog_suspended: AtomicUsize::new(0),
            memory_limit,
            memory_lifetime_limit,
            guard_layers: crate::mem_guard::jsc_guard_layers(),
            memory_oom: AtomicBool::new(false),
            memory_window: AtomicUsize::new(0),
            memory_rss_base: AtomicU64::new(0),
            memory_heap_checked_ms: AtomicU64::new(0),
            memory_rss_world_base: AtomicU64::new(0),
            host_fns: Mutex::new(HashMap::new()),
            pending_lengths: Mutex::new(Vec::new()),
            pending_len_count: AtomicUsize::new(0),
        }
    }

    /// Publish this context in the trampolines' routing table.
    fn register(arc: &Arc<JscShared>) {
        CONTEXTS
            .lock()
            .unwrap()
            .insert(arc.ctx as usize, Arc::downgrade(arc));
    }

    /// Install (or clear) the polling interrupt handler.
    fn set_poll_handler(&self, handler: Option<Arc<dyn Fn() -> bool + Send + Sync>>) {
        *self.poll_handler.lock().unwrap() = handler;
        self.refresh_limit();
    }

    /// Recompute whether this context needs the group limit armed and
    /// transition the shared refcount at the boundary.
    ///
    /// Idempotent: `needs_limit` records the last decision so repeated
    /// calls (every `eval`, every `set_poll_handler`) never double-count
    /// the group refcount.
    fn refresh_limit(&self) {
        // KYVELIX-WKA37: a suspended (trusted install) context never claims
        // the group timer — the install must run without a watchdog.
        let needs = self.watchdog_suspended.load(Ordering::SeqCst) == 0
            && (self.deadline.lock().unwrap().is_some()
                || self.poll_handler.lock().unwrap().is_some()
                || self.memory_window.load(Ordering::SeqCst) > 0);
        let was = self.needs_limit.swap(needs, Ordering::SeqCst);
        match (was, needs) {
            (false, true) => self.group.add_armed(),
            (true, false) => self.group.remove_armed(),
            _ => {}
        }
    }

    /// Release this context's claim on the group limit (used by `Drop`).
    fn release_limit(&self) {
        if self.needs_limit.swap(false, Ordering::SeqCst) {
            self.group.remove_armed();
        }
    }

    /// KYVELIX-WKA37: run a **trusted, engine-internal** evaluation (the
    /// prelude install) with the group watchdog suspended.
    ///
    /// Why this exists (evidence in `wka37-report.md`): on the JSC backend the
    /// dom prelude install of a `<iframe>` realm is a nested engine call
    /// (page JS → `__kyvelix_create_frame_context` host fn → new realm →
    /// install). The group execution-time limit is shared by every realm, so
    /// the watchdog ticks every [`INTERRUPT_QUANTUM_SECS`] *while the install
    /// runs*; the trampoline re-arms the limit from inside its own callback
    /// and, on this JSC build, a tick that lands mid-install leaves
    /// `JavaScript execution terminated.` pending in the VM. The install's
    /// `JSScriptEvaluate` then reports `Interrupted`, cdp abandons that realm
    /// with a partially installed prelude (`__kyDocBaseURL` missing ⇒ the
    /// frame's `baseURI` is recomputed live instead of being a creation-time
    /// snapshot ⇒ WPT `dom/nodes/Document-base-url-not-live.window.js`
    /// fails 3/3), and the pending termination poisons the next engine call.
    ///
    /// The install is our own bounded code (never page-controlled), so the
    /// watchdog is pure loss there: suspend it, force-clear the group timer
    /// for the duration (even when a sibling world still claims it), and
    /// restore the previous deadline / claim on drop. A/B on the artifact:
    /// with the watchdog armed at all (`KYVELIX_JSC_GUARD_LAYERS=0` +
    /// both budgets 0 still fails) the test is 3/3 Regression; with no
    /// watchdog armed at all it is 3/3 Pass.
    fn suspend_watchdog(&self) -> WatchdogSuspend<'_> {
        self.watchdog_suspended.fetch_add(1, Ordering::SeqCst);
        let prev_deadline = {
            let mut guard = self.deadline.lock().unwrap();
            let prev = *guard;
            *guard = None;
            prev
        };
        let prev_needs = self.needs_limit.swap(false, Ordering::SeqCst);
        if prev_needs {
            self.group.remove_armed();
        }
        // Force-clear: the install runs on this thread and must not be cut
        // even when a sibling world still claims the timer (`armed > 0`).
        self.group.clear_limit();
        // The one-shot flags are NOT cleared here: `consume_pending_termination`
        // reads them to decide whether a cut from an earlier drain is still
        // pending in the VM.
        WatchdogSuspend {
            shared: self,
            prev_deadline,
            prev_needs,
        }
    }

    // -----------------------------------------------------------------
    // KYVELIX-WKA13 — per-page memory guard (JSC half)
    // -----------------------------------------------------------------

    fn memory_guard_on(&self) -> bool {
        self.memory_limit > 0
    }

    /// KYVELIX-WKA22: is `layer` enabled for this world?
    fn layer_on(&self, layer: u32) -> bool {
        self.guard_layers & layer != 0
    }

    /// Enter one engine call (eval / job drain / host-eval hook). The
    /// outermost entry snapshots RSS and arms the watchdog trampoline (the
    /// execution-time limit is normally already armed by the per-eval script
    /// budget, so this only matters for paths that arm no deadline, e.g.
    /// `eval_host_error`); nested calls keep the outer baseline so the
    /// window is one eval, not one inner statement.
    ///
    /// WKA22: the baseline comes from the process-wide [`rss_cached`]
    /// sample (5 ms TTL), so an eval-dense page performs no `statm` syscall
    /// at all — the watchdog refreshes the sample every 50 ms of CPU.
    fn enter_memory_window(&self) -> Option<JscMemoryWindow<'_>> {
        if !self.memory_guard_on() {
            return None;
        }
        if self.memory_window.fetch_add(1, Ordering::SeqCst) == 0 {
            let base = crate::mem_guard::rss_cached(MEMORY_RSS_BASE_TTL_MS).unwrap_or(0);
            self.memory_rss_base.store(base, Ordering::SeqCst);
            // Armed through `refresh_limit` (memory_window > 0).
            self.refresh_limit();
        }
        Some(JscMemoryWindow { shared: self })
    }

    /// Has the running eval's RSS grown past the budget since the window
    /// opened? Called from the watchdog trampoline (the JS thread at a VM
    /// safepoint, ~every 50 ms of CPU) — deliberately a cached `statm` read,
    /// never the O(live cells) `JSGetMemoryUsageStatistics` walk.
    ///
    /// RSS is a *superset* of the JS heap, so trip at the budget itself:
    /// that leaves a legitimate page whose RSS is ~1.06 GB (W184A's
    /// 105-realm `Document-characterSet-normalization` fixture) untouched
    /// under the 1.5 GiB default while bounding a runaway at ~1.8 GB, i.e.
    /// under the 2 GB per-page ceiling this wave targets.
    /// KYVELIX-WKA64 (WKA66 fix spec): the in-eval RSS bound this world runs
    /// with.
    ///
    /// * **Single-realm world** → the per-eval BURST budget
    ///   ([`JscShared::memory_limit`], 1536 MiB by default). That is the
    ///   hostile signal: a runaway allocating inside one evaluation.
    /// * **Multi-realm world** (a frame-heavy page: WPT
    ///   `Document-characterSet-normalization-1/-2` builds **105** iframe
    ///   realms) → the page LIFETIME ceiling
    ///   ([`JscShared::memory_lifetime_limit`],
    ///   `DEFAULT_JSC_LIFETIME_LIMIT_MB` = 2048 MiB, honouring
    ///   `KYVELIX_JSC_MEMORY_LIFETIME_MB`). WKA22 measured that fixture's
    ///   *legitimate* growth at **1.73 GiB** (1.79 GB peak RSS, guard-off
    ///   control that passes), i.e. above the burst budget — so applying the
    ///   burst bound inside a multi-realm world terminated a legitimate page
    ///   (`[WKA37] jsc watchdog terminated (memory): … armed=2 window=2`) and
    ///   the two tests failed at 112–141 s. A runaway in such a world is still
    ///   bounded, at 2048 MiB.
    ///
    /// An explicit `RuntimeOptions::memory_limit` sets BOTH bounds to the same
    /// value (see `JscEngine::new_runtime`), so an embedder's strict cap is
    /// never loosened by this rule.
    ///
    /// `group.live > 1` is the stable "more than one realm in this group"
    /// signal (realms stay live for the page's lifetime, so the bound does not
    /// flap between realm installs); `group.armed > 1` covers the instant a
    /// realm's eval is nested inside the parent's before `live` is published.
    /// KYVELIX-WKA64: does this group host more than one realm (a frame-heavy
    /// page)? `live` is the stable signal (realms stay live for the page's
    /// lifetime, so the answer does not flap between realm installs); `armed`
    /// covers the instant a realm's eval is nested inside the parent's before
    /// `live` is published.
    fn is_multi_realm(&self) -> bool {
        self.group.live.load(Ordering::SeqCst) > 1
            || self.group.armed.load(Ordering::SeqCst) > 1
    }

    fn memory_rss_limit(&self) -> u64 {
        if self.is_multi_realm() {
            self.memory_lifetime_limit.max(self.memory_limit)
        } else {
            self.memory_limit
        }
    }

    fn memory_rss_over(&self) -> Option<u64> {
        if !self.memory_guard_on() || !self.layer_on(crate::mem_guard::JSC_LAYER_RSS) {
            return None;
        }
        if self.memory_window.load(Ordering::SeqCst) == 0 {
            return None;
        }
        let base = self.memory_rss_base.load(Ordering::SeqCst);
        if base == 0 {
            return None;
        }
        let now = crate::mem_guard::rss_cached(MEMORY_TRAMPOLINE_TTL_MS)?;
        let used = now.saturating_sub(base);
        // KYVELIX-WKA64: burst bound for a single-realm world, page lifetime
        // ceiling for a frame-heavy (multi-realm) one — see `memory_rss_limit`.
        if used <= self.memory_rss_limit() {
            return None;
        }
        // KYVELIX-WKA64 (WKA66's "cheaper alternative"): in a MULTI-REALM world
        // an RSS trip is only a **suspect**, never a verdict. RSS is a superset
        // of the JS heap, and a frame-heavy page legitimately pays 105 dom
        // preludes plus their compiled code, so its RSS grows far past what its
        // live JS heap does. Confirm with the group's live-heap sample — cached
        // per VM group, so this is at most one O(live cells) walk per
        // `MEMORY_HEAP_SAMPLE_MS` for the whole page (zero for any page that
        // never crosses the ceiling) — and terminate only when the heap itself
        // is over the page lifetime ceiling. Measured: the WPT
        // `Document-characterSet-normalization-1/-2` fixture (105 realms) trips
        // the 2048 MiB RSS *delta* on the current tree while its live heap is
        // under the ceiling, and the same page passes with the guard off.
        // An unavailable heap number keeps the RSS verdict, so the hostile
        // bound is never weakened by this confirmation step.
        if self.is_multi_realm() {
            let limit = self.memory_lifetime_limit.max(self.memory_limit);
            let over = match self.group.heap_sample(self.ctx, MEMORY_HEAP_SAMPLE_MS, limit) {
                Some(heap) => heap > limit,
                None => true,
            };
            return over.then_some(used);
        }
        Some(used)
    }

    /// KYVELIX-WKA13/WKA22: live-heap / lifetime check at eval entry.
    ///
    /// Bounds **total page growth**, not one eval (that is the watchdog's
    /// burst budget). It measures the VM **group's** live heap (JSC's
    /// allocator boundary and the only heap number the C API exposes) — but
    /// **only** once this world's process RSS has grown by its whole
    /// *lifetime* ceiling ([`JscShared::memory_lifetime_limit`], default
    /// `KYVELIX_JSC_MEMORY_LIFETIME_MB` = 2048 MiB) over the base sampled at
    /// its first eval, and then at most once per [`MEMORY_HEAP_CHECK_MS`] per
    /// world with the answer cached per VM group for
    /// [`MEMORY_HEAP_SAMPLE_MS`]. That gate is sound (the JS heap is a subset
    /// of RSS) and load-bearing: `JSGetMemoryUsageStatistics` walks every live
    /// cell, and a frame-heavy page (105 realms, each a separate runtime
    /// sharing the group) paid that walk once per realm — enough to blow
    /// W716A's 30 s script budget on `Document-characterSet-normalization`
    /// (WKA13 measured the regression, WKA22 removed the per-realm walk).
    /// A page under its ceiling performs **zero** heap walks.
    ///
    /// WKA22: the world-budget gate is evaluated against the cached RSS
    /// sample ([`crate::mem_guard::rss_latest`], no clock read, no syscall),
    /// so the per-eval cost of this backstop is two atomic loads; the single
    /// fresh sample is taken once per world, when the baseline is set.
    fn memory_heap_over_at_entry(&self) -> Option<u64> {
        if !self.memory_guard_on() || !self.layer_on(crate::mem_guard::JSC_LAYER_HEAP) {
            return None;
        }
        // One fresh `statm` read per *world* (105 for the frame-heavy WPT
        // fixture) fixes the budget baseline at "this world's first eval";
        // every later eval only reads the shared cache.
        let world_base = self.memory_rss_world_base.load(Ordering::Relaxed);
        let base = if world_base == 0 {
            let fresh = crate::mem_guard::rss_fresh()?.max(1);
            self.memory_rss_world_base.store(fresh, Ordering::Relaxed);
            return None;
        } else {
            world_base
        };
        let rss = crate::mem_guard::rss_latest()?;
        if rss <= base.saturating_add(self.memory_lifetime_limit) {
            return None;
        }
        // Over the gate: from here on the page is a suspect, so pay the
        // clock to throttle the (group-cached) walk.
        let now = now_millis();
        let last = self.memory_heap_checked_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) < MEMORY_HEAP_CHECK_MS {
            return None;
        }
        self.memory_heap_checked_ms.store(now, Ordering::Relaxed);
        let heap =
            self.group
                .heap_sample(self.ctx, MEMORY_HEAP_SAMPLE_MS, self.memory_lifetime_limit)?;
        (heap > self.memory_lifetime_limit).then_some(heap)
    }

    /// The eval-entry veto: a world that already blew its budget (or whose
    /// page heap is over it) runs no more JS this navigation.
    fn memory_entry_veto(&self) -> Option<JsError> {
        if !self.memory_guard_on() || !self.layer_on(crate::mem_guard::JSC_LAYER_VETO) {
            return None;
        }
        if self.memory_oom.load(Ordering::SeqCst) {
            return Some(crate::mem_guard::oom_error(
                "jsc",
                self.memory_limit,
                self.memory_limit,
            ));
        }
        self.memory_heap_over_at_entry().map(|used| {
            self.memory_oom.store(true, Ordering::SeqCst);
            crate::mem_guard::note_trip(
                "jsc",
                used,
                self.memory_lifetime_limit,
                "group heap over the page lifetime ceiling",
            );
            crate::mem_guard::oom_error("jsc", used, self.memory_lifetime_limit)
        })
    }

    /// The error a terminated-by-guard eval reports.
    fn memory_oom_error(&self) -> JsError {
        crate::mem_guard::oom_error("jsc", self.memory_limit, self.memory_limit)
    }

    /// Read a string property off an object, ignoring exceptions.
    unsafe fn get_string_property(&self, object: ffi::JSObjectRef, name: &str) -> Option<String> {
        let key = ffi::string_from_str(name);
        let value = ffi::JSObjectGetProperty(self.ctx, object, key, std::ptr::null_mut());
        ffi::JSStringRelease(key);
        if value.is_null() || !ffi::JSValueIsString(self.ctx, value) {
            return None;
        }
        let display = ffi::JSValueToStringCopy(self.ctx, value, std::ptr::null_mut());
        if display.is_null() {
            return None;
        }
        let out = ffi::string_to_string(display);
        ffi::JSStringRelease(display);
        Some(out)
    }

    /// Is `value` an instance of the global constructor `name`?
    unsafe fn is_instance_of_global(&self, value: ffi::JSValueRef, name: &str) -> bool {
        let global = ffi::JSContextGetGlobalObject(self.ctx);
        let key = ffi::string_from_str(name);
        let ctor = ffi::JSObjectGetProperty(self.ctx, global, key, std::ptr::null_mut());
        ffi::JSStringRelease(key);
        if ctor.is_null() || !ffi::JSValueIsObject(self.ctx, ctor) {
            return false;
        }
        let ctor_obj = ctor as ffi::JSObjectRef;
        let mut exc: ffi::JSValueRef = std::ptr::null();
        let result = ffi::JSValueIsInstanceOfConstructor(self.ctx, value, ctor_obj, &mut exc);
        // A local exception here (e.g. the global was shadowed by a
        // non-constructor) is discarded — the C API carries exceptions
        // only through out-params, so there is no pending state to clear.
        result && exc.is_null()
    }

    /// Convert a JSC exception value into the engine-agnostic [`JsError`].
    fn exception_to_error(&self, exc: ffi::JSValueRef) -> JsError {
        // KYVELIX-WKA13: a watchdog termination the memory guard asked for
        // is an OOM, not a deadline — report it as one.
        if self.memory_oom.load(Ordering::SeqCst) {
            self.deadline_fired.store(false, Ordering::SeqCst);
            self.abort_fired.store(false, Ordering::SeqCst);
            return self.memory_oom_error();
        }
        if self.deadline_fired.swap(false, Ordering::SeqCst) {
            return JsError::Timeout;
        }
        if self.abort_fired.swap(false, Ordering::SeqCst) {
            return JsError::Interrupted;
        }
        // SAFETY: `exc` is a live value in this context.
        unsafe {
            if !ffi::JSValueIsObject(self.ctx, exc) {
                // A thrown primitive (`throw 42`): no name/message/stack.
                let display = self.display_string(exc);
                // KYVELIX-WKA22: see the termination-sentinel note below.
                if display == "JavaScript execution terminated."
                    || display == "JavaScript execution terminated"
                {
                    return JsError::Interrupted;
                }
                return JsError::Exception {
                    name: "Error".to_string(),
                    message: display,
                    stack: Vec::new(),
                    raw_stack: String::new(),
                };
            }
            let object = exc as ffi::JSObjectRef;
            let name = self
                .get_string_property(object, "name")
                .unwrap_or_else(|| "Error".to_string());
            let message = self
                .get_string_property(object, "message")
                .unwrap_or_default();
            let raw_stack = self
                .get_string_property(object, "stack")
                .unwrap_or_default();
            // KYVELIX-WKA22: WebKit's *termination sentinel* is a cut, not a
            // page error. It is raised when a watchdog termination was
            // requested in this VM — including a cut that happened inside the
            // microtask drain JSC performs when an eval's `JSLockHolder` is
            // released. That cut is invisible to the C API (the eval returns
            // its value with no exception), so the *next* engine call is the
            // one that sees it. Classifying it as a generic `Error` broke the
            // fail-open contract (`run_jobs` returned `Err` instead of `Ok`,
            // W761A `infinite_microtask_chain_is_cut_by_the_job_pump_budget`,
            // which failed intermittently on the shared CI runners).
            if message == "JavaScript execution terminated."
                || message == "JavaScript execution terminated"
            {
                return JsError::Interrupted;
            }
            JsError::Exception {
                name,
                message,
                stack: parse_stack(&raw_stack),
                raw_stack,
            }
        }
    }

    /// KYVELIX-W500A: convert a JSC exception value into a structured
    /// [`crate::function::HostError`], preserving custom own properties
    /// (e.g. `__kyNativeUnsupported`). Used by `eval_host_error`.
    fn exception_to_host_error(&self, exc: ffi::JSValueRef) -> crate::function::HostError {
        // KYVELIX-WKA13: the memory guard's termination is an OOM.
        if self.memory_oom.load(Ordering::SeqCst) {
            self.deadline_fired.store(false, Ordering::SeqCst);
            self.abort_fired.store(false, Ordering::SeqCst);
            return crate::function::HostError::new(
                "InternalError",
                match self.memory_oom_error() {
                    JsError::Exception { message, .. } => message,
                    other => other.to_string(),
                },
            );
        }
        if self.deadline_fired.swap(false, Ordering::SeqCst)
            || self.abort_fired.swap(false, Ordering::SeqCst)
        {
            return crate::function::HostError::new("InternalError", "interrupted");
        }
        // SAFETY: `exc` is a live value in this context.
        unsafe {
            if !ffi::JSValueIsObject(self.ctx, exc) {
                let display = self.display_string(exc);
                return crate::function::HostError::new("Error", display);
            }
            let object = exc as ffi::JSObjectRef;
            let name = self
                .get_string_property(object, "name")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Error".to_string());
            let message = self
                .get_string_property(object, "message")
                .unwrap_or_default();
            let raw_stack = self
                .get_string_property(object, "stack")
                .unwrap_or_default();
            let mut props = serde_json::Map::new();
            let names = ffi::JSObjectCopyPropertyNames(self.ctx, object);
            if !names.is_null() {
                let count = ffi::JSPropertyNameArrayGetCount(names).min(64);
                for index in 0..count {
                    let name_ref = ffi::JSPropertyNameArrayGetNameAtIndex(names, index);
                    let key = ffi::string_to_string(name_ref);
                    if key == "name" || key == "message" || key == "stack" {
                        continue;
                    }
                    let key_ref = ffi::string_from_str(&key);
                    let property =
                        ffi::JSObjectGetProperty(self.ctx, object, key_ref, std::ptr::null_mut());
                    ffi::JSStringRelease(key_ref);
                    if !property.is_null() {
                        let mut seen = HashSet::new();
                        props.insert(key, value_to_json(self, property, 0, &mut seen));
                    }
                }
                ffi::JSPropertyNameArrayRelease(names);
            }
            crate::function::HostError {
                name,
                message,
                stack: if raw_stack.is_empty() {
                    None
                } else {
                    Some(raw_stack)
                },
                props,
            }
        }
    }

    /// `String(value)` for any JSC value.
    unsafe fn display_string(&self, value: ffi::JSValueRef) -> String {
        let display = ffi::JSValueToStringCopy(self.ctx, value, std::ptr::null_mut());
        if display.is_null() {
            return String::new();
        }
        let out = ffi::string_to_string(display);
        ffi::JSStringRelease(display);
        out
    }
}

// SAFETY: `JscShared` owns a raw `JSGlobalContextRef` plus its context
// group. A JSC context is used from exactly one thread at a time (the same
// discipline the QuickJS backend follows), and every access goes through
// the `Arc<JscShared>` the handles hold — so the raw pointers never race.
// The `Send`/`Sync` impls exist because the seam's trait objects must
// cross the host's per-tab thread boundaries.
unsafe impl Send for JscShared {}
unsafe impl Sync for JscShared {}

impl Drop for JscShared {
    fn drop(&mut self) {
        // Unregister first: the C trampolines must not find this context
        // once it starts dying.
        CONTEXTS.lock().unwrap().remove(&(self.ctx as usize));
        // KYVELIX-W488A: drop the async-host-call pump hook for this context.
        crate::async_host::unregister_context(self.ctx as usize);
        CONTEXT_GEN.fetch_add(1, Ordering::Release);
        // Release this context's claim on the shared group limit (clears
        // the group timer only if this was the last context needing it).
        self.release_limit();
        // KYVELIX-W361A: sweep the VM before the world is released. Every
        // world of this runtime shares one VM, so a closed tab's
        // unreachable objects (its prelude compile temporaries, its page
        // heap) stay resident until some later world's GC — a create/close
        // soak used to retain ~10 MB per closed tab forever. Collecting
        // here makes the teardown actually free. `KYVELIX_JSC_GC_ON_TEARDOWN=0`
        // disables it (A/B measurement / rollback switch).
        // KYVELIX-W404A: release Rust-side per-context registrations before
        // the VM collection/release so host-fn closures (and any values they
        // may hold) are dropped deterministically while the context is live.
        self.host_fns.lock().unwrap().clear();
        self.pending_lengths.lock().unwrap().clear();
        self.pending_len_count.store(0, Ordering::Relaxed);
        // SAFETY: this is the owning reference; nothing else uses `ctx`
        // after this point (the registry entry is gone and every value
        // handle that could touch it holds an `Arc` to this struct). The
        // group outlives the context: this struct's `Arc<JscGroup>` field
        // drops only after this `drop` body runs.
        unsafe { ffi::JSGlobalContextRelease(self.ctx) };
        // KYVELIX-W461A: this world is gone; update the group's live count
        // before deciding whether to collect.
        self.group.live.fetch_sub(1, Ordering::Relaxed);
        // KYVELIX-W404A: collect *after* the release, otherwise the dying
        // context's own global object and prelude surface are still rooted
        // and survive the collection. The synchronous hook needs any live
        // context of the same group; if this was the last one, a temporary
        // context supplies the VM handle (and its own heap is collected by
        // the next world's teardown).
        if jsc_gc_on_teardown() {
            self.collect_group_after_release();
        }
    }
}

impl JscShared {
    /// Run a synchronous full collection on this context's group after this
    /// context was released, using another live context of the group (or a
    /// short-lived temporary one when this was the last).
    ///
    /// KYVELIX-W461A: with a multi-world group, a full collection scans every
    /// live world's heap and holds the group VM lock, stalling all sibling
    /// tabs. Batch teardown collections: run one full GC every
    /// `KYVELIX_JSC_TEARDOWN_GC_EVERY` closed worlds (default 4), and always
    /// when the group becomes empty. This bounds closed-world retention to a
    /// few worlds while cutting teardown GC count 4x.
    fn collect_group_after_release(&self) {
        let live = self.group.live.load(Ordering::Relaxed);
        let every = teardown_gc_every();
        if live > 0 && every > 1 {
            let n = self.group.closed_since_gc.fetch_add(1, Ordering::Relaxed) + 1;
            if n < every {
                return;
            }
        }
        self.group.closed_since_gc.store(0, Ordering::Relaxed);
        let group_raw = self.group.raw();
        let t = if prof_enabled() {
            Some(Instant::now())
        } else {
            None
        };
        // Collect a live context handle from another world in the same
        // group. Keep the Arc alive across the call.
        let anchor = {
            let guard = CONTEXTS.lock().unwrap();
            guard
                .values()
                .filter_map(Weak::upgrade)
                .find(|shared| shared.group.raw() == group_raw)
        };
        if let Some(anchor) = anchor {
            jsc_collect_sync(anchor.ctx);
            if let Some(t) = t {
                prof_add(
                    &P_TEARDOWN_NS,
                    &P_TEARDOWN_N,
                    None,
                    t.elapsed().as_nanos() as u64,
                );
            }
            return;
        }
        // Last context of the group: create a temporary context just to
        // reach the group's VM for the synchronous collection. It is
        // released immediately; the next world creation/teardown sweeps
        // its tiny dead surface.
        let temp = unsafe { ffi::JSGlobalContextCreateInGroup(group_raw, std::ptr::null_mut()) };
        if !temp.is_null() {
            jsc_collect_sync(temp);
            unsafe { ffi::JSGlobalContextRelease(temp) };
        }
        if let Some(t) = t {
            prof_add(
                &P_TEARDOWN_NS,
                &P_TEARDOWN_N,
                None,
                t.elapsed().as_nanos() as u64,
            );
        }
    }

    /// KYVELIX-W745A: live bytes of this context's **VM heap** (JSC's
    /// `Heap::statistics().size()`, surfaced through the
    /// `JSGetMemoryUsageStatistics` object that `JscContext::heap_stats`
    /// already reads since W389A).
    ///
    /// The heap is per context **group**, so with the shared group this is
    /// the whole VM's live JS heap — exactly what a create/close soak needs
    /// to separate a rooted leak (live bytes grow per world) from allocator
    /// slack (live flat, RSS up). `None` when the library cannot report.
    ///
    /// KYVELIX-W755A: delegates to [`JscHeapStats::bytes_used`], so an
    /// unsupported library reports `None` instead of a silent 0.
    fn heap_size_bytes(&self) -> Option<u64> {
        // SAFETY: `self.ctx` is live for the duration of the call; the
        // statistics object is read synchronously (no collection can run).
        unsafe { memory_statistics(self.ctx) }.and_then(|s| s.bytes_used())
    }
}

// -------------------------------------------------------------------
// Interrupt trampoline (execution time limit)
// -------------------------------------------------------------------

/// C callback invoked by JavaScriptCore when the execution-time limit
/// fires. **Returns `true` to terminate execution, `false` to keep
/// running** (see [`ffi::JSContextGroupExecutionTimeLimitCallback`]).
///
/// A `false` return alone does not re-arm the watchdog — JSC asks once
/// and then goes quiet — so every "keep running" path re-arms the limit
/// for another [`INTERRUPT_QUANTUM_SECS`]. That is what turns the
/// one-shot watchdog into a poller for the eval deadline and for the
/// seam's interrupt handler.
///
/// The limit itself is **per group** (shared by every world of a
/// runtime), so re-arming goes through the group; the *decision* stays
/// per context — this callback is handed the executing context and only
/// ever consults that context's own deadline and poll handler, so a
/// deadline set on one world can only terminate that world.
/// KYVELIX-WKA37: `KYVELIX_JSC_WATCHDOG_TRACE=1` reports every watchdog
/// termination with the reason and the context it landed on. A cut inside a
/// microtask drain is invisible to the C API and surfaces one engine call
/// later as `JavaScript execution terminated.`, so without this line the
/// culprit call is impossible to identify from a log.
fn watchdog_trace(why: &str, shared: &JscShared, ctx: ffi::JSContextRef) {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| match std::env::var_os("KYVELIX_JSC_WATCHDOG_TRACE") {
        Some(v) => !matches!(v.to_string_lossy().as_ref(), "0" | "" | "false" | "off" | "no"),
        None => false,
    }) {
        return;
    }
    eprintln!(
        "[WKA37] jsc watchdog terminated ({why}): ctx={:p} armed={} window={} deadline_fired={}",
        ctx,
        shared.group.armed.load(Ordering::SeqCst),
        shared.memory_window.load(Ordering::SeqCst),
        shared.deadline_fired.load(Ordering::SeqCst),
    );
}

extern "C" fn interrupt_trampoline(
    ctx: ffi::JSContextRef,
    _user_data: *mut std::os::raw::c_void,
) -> bool {
    let Some(shared) = context_for(ctx) else {
        // Unknown context: nothing to ask, so let it run.
        return false;
    };
    // KYVELIX-WKA37: a trusted, engine-internal call (the prelude install)
    // suspends the watchdog: never terminate it and never re-arm from here
    // (the suspension's Drop restores the timer).
    if shared.watchdog_suspended.load(Ordering::SeqCst) > 0 {
        return false;
    }
    // 1. Eval deadline: one-shot, terminates when elapsed.
    {
        let mut guard = shared.deadline.lock().unwrap();
        if let Some(deadline) = *guard {
            if Instant::now() >= deadline {
                *guard = None;
                shared.deadline_fired.store(true, Ordering::SeqCst);
                watchdog_trace("deadline", &shared, ctx);
                return true; // terminate
            }
        }
    }
    // 2. KYVELIX-WKA13: per-page memory guard. The RSS delta of the
    //    running eval is a cheap, allocation-free proxy for "this page is
    //    allocating without bound" (JSC exposes no hard cap; see
    //    `crate::mem_guard`). Returning `true` terminates the world's
    //    script through JSC's watchdog path — an *uncatchable*
    //    termination, so a hostile `try { ... } catch {}` retry loop
    //    cannot swallow it the way QuickJS's catchable OOM can.
    if let Some(used) = shared.memory_rss_over() {
        shared.memory_oom.store(true, Ordering::SeqCst);
        crate::mem_guard::note_trip(
            "jsc",
            used,
            shared.memory_rss_limit(),
            "rss delta during eval",
        );
        watchdog_trace("memory", &shared, ctx);
        return true; // terminate
    }
    // 3. Polling interrupt handler: `true` keeps running.
    let handler = shared.poll_handler.lock().unwrap().clone();
    match handler {
        Some(handler) => {
            if handler() {
                shared.group.rearm();
                false
            } else {
                shared.abort_fired.store(true, Ordering::SeqCst);
                watchdog_trace("poll-handler", &shared, ctx);
                true // terminate
            }
        }
        // Deadline-only arming: keep polling until it elapses.
        None => {
            shared.group.rearm();
            false
        }
    }
}

// -------------------------------------------------------------------
// Host-function trampoline
// -------------------------------------------------------------------

/// C callback for every host function created by
/// [`JsContextHandle::register_fn`] / [`JsContextHandle::register_fn_js`].
///
/// Recovers the registry key from the [`HOST_FN_MARKER`] property stamped
/// on the function object, converts the arguments into engine-agnostic
/// value handles, calls the seam closure through a facade over the live
/// context, and converts the result back into a `JSValueRef`.
extern "C" fn host_fn_trampoline(
    ctx: ffi::JSContextRef,
    function: ffi::JSObjectRef,
    _this_object: ffi::JSObjectRef,
    argument_count: usize,
    arguments: *const ffi::JSValueRef,
    exception: *mut ffi::JSValueRef,
) -> ffi::JSValueRef {
    // KYVELIX-W454A: recover the routing data from the hidden marker object
    // attached to the function (private data pointer). No global context map,
    // no string conversion, no HashMap lookup, no mutex on the hot path.
    // A per-thread direct-mapped cache keyed by (context generation,
    // function pointer) skips the ~300 ns marker property lookup on repeated
    // calls to the same host function.
    let t = if prof_enabled() {
        Some(Instant::now())
    } else {
        None
    };
    let gen = CONTEXT_GEN.load(Ordering::Acquire);
    let mut data_ptr = host_fn_cache_get(function, gen);
    if data_ptr.is_null() {
        let marker = host_fn_marker_string();
        let marker_value =
            unsafe { ffi::JSObjectGetProperty(ctx, function, marker, std::ptr::null_mut()) };
        if marker_value.is_null() || !unsafe { ffi::JSValueIsObject(ctx, marker_value) } {
            unsafe {
                set_exception(
                    ctx,
                    exception,
                    "host function is not registered on this context",
                )
            };
            return unsafe { ffi::JSValueMakeUndefined(ctx) };
        }
        data_ptr = unsafe {
            ffi::JSObjectGetPrivate(marker_value as ffi::JSObjectRef) as *const HostFnData
        };
        if data_ptr.is_null() {
            unsafe {
                set_exception(
                    ctx,
                    exception,
                    "host function is not registered on this context",
                )
            };
            return unsafe { ffi::JSValueMakeUndefined(ctx) };
        }
        host_fn_cache_put(function, gen, data_ptr);
    }
    // SAFETY: the marker object's private data is a live Box<HostFnData>
    // owned by the marker object (freed in its finalize callback).
    let data = unsafe { &*data_ptr };
    let Some(shared) = data.shared.upgrade() else {
        unsafe { set_exception(ctx, exception, "host function was unregistered") };
        return unsafe { ffi::JSValueMakeUndefined(ctx) };
    };
    let Some(entry) = data.entry.upgrade() else {
        unsafe { set_exception(ctx, exception, "host function was unregistered") };
        return unsafe { ffi::JSValueMakeUndefined(ctx) };
    };

    // Convert the raw arguments into engine-agnostic handles. KYVELIX-W454A:
    // these are **borrowed** handles — the values are rooted by the live JS
    // call frame for the whole callback, and the seam's `&[Box<dyn
    // JsValueHandle>]` cannot move a handle out of the slice, so the
    // protect/unprotect pair per argument (~400 ns) is unnecessary. Up to 8
    // arguments live in a stack array (no Vec allocation).
    //
    // KYVELIX-WKA25: time the argument marshalling (the profiler is off by
    // default, so `t_args` is `None` and the clock is never read).
    let t_args = if t.is_some() { Some(Instant::now()) } else { None };
    const STACK_ARGS: usize = 8;
    let mut stack_args: [std::mem::MaybeUninit<Box<dyn JsValueHandle>>; STACK_ARGS] =
        unsafe { std::mem::MaybeUninit::uninit().assume_init() };
    let mut heap_args: Vec<Box<dyn JsValueHandle>> = Vec::new();
    let args: &[Box<dyn JsValueHandle>] = if argument_count <= STACK_ARGS {
        for index in 0..argument_count {
            // SAFETY: `arguments` points at `argument_count` live values.
            let value = unsafe { *arguments.add(index) };
            stack_args[index].write(Box::new(JscValueHandle::new_borrowed(
                shared.clone(),
                value,
            )));
        }
        unsafe {
            std::slice::from_raw_parts(
                stack_args.as_ptr() as *const Box<dyn JsValueHandle>,
                argument_count,
            )
        }
    } else {
        heap_args.reserve(argument_count);
        for index in 0..argument_count {
            let value = unsafe { *arguments.add(index) };
            heap_args.push(Box::new(JscValueHandle::new_borrowed(
                shared.clone(),
                value,
            )));
        }
        &heap_args
    };

    // Facade over the live context: the closure gets the same
    // `&mut dyn JsContextHandle` it would get from any backend.
    let mut facade = JscContext {
        shared: shared.clone(),
    };

    if let Some(ta) = t_args {
        P_HOST_ARGS_NS.fetch_add(ta.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    let out = match &*entry {
        HostFnEntry::Json(f) => match f(&mut facade, args) {
            Ok(json) => {
                // KYVELIX-WKA25: reply marshalling (JSON -> JS) is the half
                // of a host round trip the seam owns; count it separately.
                let tj = if t.is_some() { Some(Instant::now()) } else { None };
                let v = json_to_value(&shared, &json);
                if let Some(tj) = tj {
                    P_HOST_JSON_NS.fetch_add(tj.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                v
            }
            Err(message) => {
                // SAFETY: `ctx` is valid.
                unsafe { set_host_exception(ctx, exception, &message) };
                unsafe { ffi::JSValueMakeUndefined(ctx) }
            }
        },
        HostFnEntry::Live(f) => match f(&mut facade, args) {
            Ok(handle) => {
                // Recover the native value behind the seam handle. The
                // handle keeps its own protect, so handing the raw pointer
                // to JSC is safe (this is the cross-realm handoff path).
                match handle.as_any().downcast_ref::<JscValueHandle>() {
                    Some(native) => native.value,
                    None => {
                        unsafe {
                            set_exception(
                                ctx,
                                exception,
                                "register_fn_js: returned value is not from the jsc backend",
                            )
                        };
                        unsafe { ffi::JSValueMakeUndefined(ctx) }
                    }
                }
            }
            Err(message) => {
                unsafe { set_host_exception(ctx, exception, &message) };
                unsafe { ffi::JSValueMakeUndefined(ctx) }
            }
        },
    };
    if argument_count <= STACK_ARGS {
        for index in 0..argument_count {
            // SAFETY: entries 0..argument_count were initialized above.
            unsafe { stack_args[index].assume_init_drop() };
        }
    }
    if let Some(t) = t {
        let ns = t.elapsed().as_nanos() as u64;
        prof_add(&P_HOST_NS, &P_HOST_N, Some(&P_HOST_MAX), ns);
        // KYVELIX-WKA25: per-host-fn table (the `name` is only populated
        // when the profiler is on, which is exactly when `t` is `Some`).
        host_name_record(&data.name, ns);
        if ns > 100_000_000 {
            eprintln!(
                "[JSCPROF-SLOW] host {} {:.0}ms live={} groups={:?}",
                data.name,
                ns as f64 / 1e6,
                live_context_count(),
                group_live_counts()
            );
        }
    }
    out
}

/// Raise a JS `Error` with `message` through the callback's exception
/// out-param.
///
/// # Safety
/// `ctx` must be a live context and `exception` either null or a valid
/// out-pointer.
unsafe fn set_exception(ctx: ffi::JSContextRef, exception: *mut ffi::JSValueRef, message: &str) {
    if exception.is_null() {
        return;
    }
    let text = ffi::string_from_str(message);
    let value = ffi::JSValueMakeString(ctx, text);
    ffi::JSStringRelease(text);
    let args = [value];
    let error = ffi::JSObjectMakeError(ctx, 1, args.as_ptr(), std::ptr::null_mut());
    if error.is_null() {
        // Could not build the Error object; fall back to the plain string
        // so the caller still sees a thrown value rather than a null.
        *exception = value;
        return;
    }
    *exception = ffi::object_as_value(error);
}

/// KYVELIX-W500A: throw a host-fn error. If `message` is a structured
/// `{"__kyError":{...}}` envelope, build a JS `Error` carrying name,
/// message, stack and custom properties; otherwise keep the historical
/// plain `Error(message)` behaviour.
unsafe fn set_host_exception(
    ctx: ffi::JSContextRef,
    exception: *mut ffi::JSValueRef,
    message: &str,
) {
    if let Some(err) = crate::function::HostError::parse_envelope(message) {
        set_exception_host_error(ctx, exception, &err);
    } else {
        set_exception(ctx, exception, message);
    }
}

/// KYVELIX-W500A: build a JS `Error` with name/message/stack and custom
/// properties from a structured host error.
unsafe fn set_exception_host_error(
    ctx: ffi::JSContextRef,
    exception: *mut ffi::JSValueRef,
    err: &crate::function::HostError,
) {
    if exception.is_null() {
        return;
    }
    let msg_text = ffi::string_from_str(&err.message);
    let msg_val = ffi::JSValueMakeString(ctx, msg_text);
    ffi::JSStringRelease(msg_text);
    let args = [msg_val];
    let error = ffi::JSObjectMakeError(ctx, 1, args.as_ptr(), std::ptr::null_mut());
    if error.is_null() {
        *exception = msg_val;
        return;
    }
    let set_prop = |key: &str, value: ffi::JSValueRef, attrs: ffi::JSPropertyAttributes| {
        let k = ffi::string_from_str(key);
        ffi::JSObjectSetProperty(ctx, error, k, value, attrs, std::ptr::null_mut());
        ffi::JSStringRelease(k);
    };
    let name_text = ffi::string_from_str(&err.name);
    let name_val = ffi::JSValueMakeString(ctx, name_text);
    ffi::JSStringRelease(name_text);
    set_prop("name", name_val, ffi::kJSPropertyAttributeDontEnum);
    if let Some(stack) = &err.stack {
        let st = ffi::string_from_str(stack);
        let sv = ffi::JSValueMakeString(ctx, st);
        ffi::JSStringRelease(st);
        set_prop("stack", sv, ffi::kJSPropertyAttributeDontEnum);
    }
    for (key, value) in &err.props {
        let converted = json_to_value_ctx(ctx, value);
        if !converted.is_null() {
            set_prop(key, converted, ffi::kJSPropertyAttributeNone);
        }
    }
    *exception = ffi::object_as_value(error);
}

/// Convert a `serde_json::Value` (a host function's JSON result) into a
/// fresh, unprotected `JSValueRef` for JSC to adopt.
fn json_to_value(shared: &JscShared, json: &serde_json::Value) -> ffi::JSValueRef {
    json_to_value_ctx(shared.ctx, json)
}

/// KYVELIX-W500A: context-only form of [`json_to_value`] (used by the
/// host-error builder, which has no `JscShared`).
fn json_to_value_ctx(ctx: ffi::JSContextRef, json: &serde_json::Value) -> ffi::JSValueRef {
    use serde_json::Value;
    // SAFETY: every call below either allocates a new value in `ctx` or
    // reads a live string; the returned reference is handed straight to
    // JSC, which adopts it.
    unsafe {
        match json {
            Value::Null => ffi::JSValueMakeNull(ctx),
            Value::Bool(b) => ffi::JSValueMakeBoolean(ctx, *b),
            Value::Number(n) => ffi::JSValueMakeNumber(ctx, n.as_f64().unwrap_or(f64::NAN)),
            Value::String(s) => {
                let text = ffi::string_from_str(s);
                let value = ffi::JSValueMakeString(ctx, text);
                ffi::JSStringRelease(text);
                value
            }
            Value::Array(_) | Value::Object(_) => {
                // KYVELIX-W454A: convert compound JSON through JSC's native
                // JSON parser (one C call) instead of per-property C API
                // calls; falls back to the recursive builder if serialization
                // or parsing fails.
                if let Ok(text_json) = serde_json::to_string(json) {
                    let text = ffi::string_from_str(&text_json);
                    let value = ffi::JSValueMakeFromJSONString(ctx, text);
                    ffi::JSStringRelease(text);
                    if !value.is_null() {
                        return value;
                    }
                }
                match json {
                    Value::Array(items) => {
                        let values: Vec<ffi::JSValueRef> = items
                            .iter()
                            .map(|item| json_to_value_ctx(ctx, item))
                            .collect();
                        ffi::object_as_value(ffi::JSObjectMakeArray(
                            ctx,
                            values.len(),
                            values.as_ptr(),
                            std::ptr::null_mut(),
                        ))
                    }
                    Value::Object(map) => {
                        let object =
                            ffi::JSObjectMake(ctx, std::ptr::null_mut(), std::ptr::null_mut());
                        for (key, value) in map {
                            let name = ffi::string_from_str(key);
                            let converted = json_to_value_ctx(ctx, value);
                            ffi::JSObjectSetProperty(
                                ctx,
                                object,
                                name,
                                converted,
                                ffi::kJSPropertyAttributeNone,
                                std::ptr::null_mut(),
                            );
                            ffi::JSStringRelease(name);
                        }
                        ffi::object_as_value(object)
                    }
                    _ => unreachable!(),
                }
            }
        }
    }
}

// -------------------------------------------------------------------
// Context
// -------------------------------------------------------------------

/// JSC context wrapper (one per global context).
pub struct JscContext {
    shared: Arc<JscShared>,
}

/// KYVELIX-W389A — VM heap counters from `JSGetMemoryUsageStatistics`.
/// The counters are **group-wide** (shared by every context in the
/// process-wide shared group), matching the JSC VM model.
///
/// KYVELIX-W755A: the W745A note that this object only carries *object-type
/// counts* is wrong for the linked JavaScriptCoreGTK 4.1 (2.52.6): a C probe
/// against the exact library returns `heapSize` / `heapCapacity` /
/// `extraMemorySize` as real numbers (15.9 MB / 20.7 MB / 0.8 MB after
/// allocating 200k objects). What *was* vacuous is the caller: a struct full
/// of zeros is indistinguishable from a measurement, so
/// [`JscHeapStats::available`] / [`JscHeapStats::bytes_used`] now say so
/// explicitly and the W404A assertions no longer pass on 0.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JscHeapStats {
    pub heap_size: u64,
    pub heap_capacity: u64,
    pub extra_memory_size: u64,
    pub object_count: u64,
    pub protected_object_count: u64,
    pub global_object_count: u64,
    pub protected_global_object_count: u64,
}

impl JscHeapStats {
    /// Did the library actually report a heap? (`heapSize` and
    /// `objectCount` are both 0 only when the symbol is absent/unsupported.)
    pub fn available(&self) -> bool {
        self.heap_size > 0 || self.object_count > 0
    }

    /// Live bytes of the VM JS heap (`Heap::statistics().size()`), or `None`
    /// when the library cannot report it — never a silent 0.
    pub fn bytes_used(&self) -> Option<u64> {
        if self.available() {
            Some(self.heap_size)
        } else {
            None
        }
    }
}

/// KYVELIX-W755A: read `JSGetMemoryUsageStatistics` for `ctx`.
///
/// Shared by [`JscContext::heap_stats`] (per-context attribution) and
/// `JscShared::heap_size_bytes` (the runtime-level `heap_bytes` the host's
/// memory diagnostics print), so both report the same numbers from the same
/// call path.
///
/// # Safety
/// `ctx` must be a live context; the statistics object is read synchronously
/// and every temporary reference is released before return.
unsafe fn memory_statistics(ctx: ffi::JSContextRef) -> Option<JscHeapStats> {
    let obj = ffi::JSGetMemoryUsageStatistics(ctx);
    if obj.is_null() {
        return None;
    }
    let get = |name: &str| -> u64 {
        let key = ffi::string_from_str(name);
        let val = ffi::JSObjectGetProperty(ctx, obj, key, std::ptr::null_mut());
        ffi::JSStringRelease(key);
        if val.is_null() {
            return 0;
        }
        let n = ffi::JSValueToNumber(ctx, val, std::ptr::null_mut());
        if n.is_finite() && n > 0.0 {
            n as u64
        } else {
            0
        }
    };
    Some(JscHeapStats {
        heap_size: get("heapSize"),
        heap_capacity: get("heapCapacity"),
        extra_memory_size: get("extraMemorySize"),
        object_count: get("objectCount"),
        protected_object_count: get("protectedObjectCount"),
        global_object_count: get("globalObjectCount"),
        protected_global_object_count: get("protectedGlobalObjectCount"),
    })
}

impl JscContext {
    /// Read the shared VM heap counters (W389A attribution hook).
    /// Returns `None` if the system JSC lacks the exported symbol at
    /// runtime (it is present in the linked 2.52.6 library).
    /// KYVELIX-W488A: native context pointer as the async-host-call bridge
    /// key (same value the `run_jobs` pump uses).
    pub(crate) fn raw_ctx_ptr(&self) -> usize {
        self.shared.ctx as usize
    }

    pub fn heap_stats(&self) -> Option<JscHeapStats> {
        // SAFETY: live context; the returned statistics object is read
        // synchronously before any collection can run.
        unsafe { memory_statistics(self.shared.ctx) }
    }

    /// Per-GC-object-type counts (W389A attribution hook). Returns an
    /// empty vec when the system library cannot provide statistics.
    pub fn heap_type_counts(&self) -> Vec<(String, u64)> {
        // SAFETY: live context; all references are released before return.
        unsafe {
            let obj = ffi::JSGetMemoryUsageStatistics(self.shared.ctx);
            if obj.is_null() {
                return Vec::new();
            }
            let key = ffi::string_from_str("objectTypeCounts");
            let counts = ffi::JSObjectGetProperty(self.shared.ctx, obj, key, std::ptr::null_mut());
            ffi::JSStringRelease(key);
            if counts.is_null() || !ffi::JSValueIsObject(self.shared.ctx, counts) {
                return Vec::new();
            }
            let counts_obj = counts as ffi::JSObjectRef;
            let names = ffi::JSObjectCopyPropertyNames(self.shared.ctx, counts_obj);
            if names.is_null() {
                return Vec::new();
            }
            let n = ffi::JSPropertyNameArrayGetCount(names);
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                let name = ffi::JSPropertyNameArrayGetNameAtIndex(names, i);
                if name.is_null() {
                    continue;
                }
                let label = ffi::string_to_string(name);
                let val = ffi::JSObjectGetProperty(
                    self.shared.ctx,
                    counts_obj,
                    name,
                    std::ptr::null_mut(),
                );
                if val.is_null() {
                    continue;
                }
                let count = ffi::JSValueToNumber(self.shared.ctx, val, std::ptr::null_mut());
                if count.is_finite() && count > 0.0 {
                    out.push((label, count as u64));
                }
            }
            ffi::JSPropertyNameArrayRelease(names);
            out
        }
    }

    /// Evaluate, converting the outcome into the seam's result type.
    /// Does not touch the deadline state (the timeout entry point owns it).
    fn eval_inner(&self, code: &str, filename: &str) -> Result<Box<dyn JsValueHandle>, JsError> {
        let t = if prof_enabled() {
            Some(Instant::now())
        } else {
            None
        };
        // KYVELIX-WKA37: mark this thread as inside an engine call, so a
        // prelude install reached from a host fn (frame-realm bootstrap)
        // takes the source route (see `ENGINE_DEPTH`).
        let _depth = EngineDepthGuard::enter();
        // KYVELIX-WKA13: refuse to run page JS in a world that already blew
        // its memory budget (sticky after a guard trip), and open this
        // call's RSS window before any JS executes.
        if let Some(err) = self.shared.memory_entry_veto() {
            return Err(err);
        }
        let _mem_window = self.shared.enter_memory_window();
        // Land any batched host-fn `length` fixes before the caller's
        // script runs, so `fn.length` is correct for everything that
        // observes it through this eval.
        self.flush_pending_lengths();
        // SAFETY: the context is live for the duration of the call; the
        // script/url strings are owned locally and released afterwards.
        let out = unsafe {
            let script = ffi::string_from_str(code);
            let url = ffi::string_from_str(filename);
            let global = ffi::JSContextGetGlobalObject(self.shared.ctx);
            let mut exc: ffi::JSValueRef = std::ptr::null();
            let result = ffi::JSEvaluateScript(self.shared.ctx, script, global, url, 1, &mut exc);
            ffi::JSStringRelease(script);
            ffi::JSStringRelease(url);
            self.finish_eval(result, exc)
        };
        if let Some(t) = t {
            let ns = t.elapsed().as_nanos() as u64;
            prof_add(&P_EVAL_NS, &P_EVAL_N, Some(&P_EVAL_MAX), ns);
            if ns > 500_000_000 {
                eprintln!(
                    "[JSCPROF-SLOW] eval {} {:.0}ms live={} groups={:?}",
                    filename,
                    ns as f64 / 1e6,
                    live_context_count(),
                    group_live_counts()
                );
            }
        }
        out
    }

    /// Package a raw eval outcome (result + exception) into the seam type.
    fn finish_eval(
        &self,
        result: ffi::JSValueRef,
        exc: ffi::JSValueRef,
    ) -> Result<Box<dyn JsValueHandle>, JsError> {
        // KYVELIX-WKA13: a guard termination can come back with no JSC
        // exception value; treat the (sticky) flag as the authority so a
        // runaway eval can never look like a successful one.
        if exc.is_null() && self.shared.memory_oom.load(Ordering::SeqCst) {
            return Err(self.shared.memory_oom_error());
        }
        if !exc.is_null() {
            return Err(self.shared.exception_to_error(exc));
        }
        // A null result with no exception cannot happen for a script
        // evaluation, but stay defensive rather than handing out null.
        if result.is_null() {
            // SAFETY: manufacturing the undefined value in a live context.
            let undefined = unsafe { ffi::JSValueMakeUndefined(self.shared.ctx) };
            return Ok(Box::new(JscValueHandle::new(
                self.shared.clone(),
                undefined,
            )));
        }
        Ok(Box::new(JscValueHandle::new(self.shared.clone(), result)))
    }

    /// KYVELIX-W500A: evaluate and return a structured host-error envelope
    /// on failure (preserves thrown custom properties). Used by
    /// `jsrt::function::eval_script_host` for the cdp eval-script hook.
    pub fn eval_host_error(
        &self,
        code: &str,
        filename: &str,
    ) -> Result<Box<dyn JsValueHandle>, String> {
        // KYVELIX-WKA13: same memory contract as `eval_inner` (this path
        // arms no deadline budget of its own, so the window is what keeps
        // the watchdog polling while it runs).
        if let Some(err) = self.shared.memory_entry_veto() {
            return Err(err.to_string());
        }
        let _mem_window = self.shared.enter_memory_window();
        self.flush_pending_lengths();
        // SAFETY: the context is live for the duration of the call; the
        // script/url strings are owned locally and released afterwards.
        unsafe {
            let script = ffi::string_from_str(code);
            let url = ffi::string_from_str(filename);
            let global = ffi::JSContextGetGlobalObject(self.shared.ctx);
            let mut exc: ffi::JSValueRef = std::ptr::null();
            let result = ffi::JSEvaluateScript(self.shared.ctx, script, global, url, 1, &mut exc);
            ffi::JSStringRelease(script);
            ffi::JSStringRelease(url);
            if !exc.is_null() {
                return Err(self.shared.exception_to_host_error(exc).to_envelope());
            }
            // KYVELIX-WKA13: a guard termination may carry no exception
            // value; the sticky flag is the authority.
            if self.shared.memory_oom.load(Ordering::SeqCst) {
                let message = match self.shared.memory_oom_error() {
                    JsError::Exception { message, .. } => message,
                    other => other.to_string(),
                };
                return Err(crate::function::HostError::new("InternalError", message).to_envelope());
            }
            if result.is_null() {
                let undefined = ffi::JSValueMakeUndefined(self.shared.ctx);
                return Ok(Box::new(JscValueHandle::new(
                    self.shared.clone(),
                    undefined,
                )));
            }
            Ok(Box::new(JscValueHandle::new(self.shared.clone(), result)))
        }
    }

    /// Create the JS function object for a host function and publish it on
    /// the global object under `name`.
    ///
    /// Takes `&self`: every field it touches is behind a `Mutex` or is a
    /// `Copy` raw pointer, so the lazy-unit installer
    /// ([`JscContext::install_lazy_prelude_unit`], which holds only a
    /// shared reference from the engine-agnostic wrapper) can register its
    /// deferred-evaluation host fn without exclusive access.
    fn install_host_fn(
        &self,
        name: &str,
        length: i32,
        entry: &Arc<HostFnEntry>,
        key: Arc<str>,
    ) -> Result<(), String> {
        // SAFETY: live context; every string reference created here is
        // released before returning.
        unsafe {
            let name_string = ffi::string_from_str(name);
            let function = ffi::JSObjectMakeFunctionWithCallback(
                self.shared.ctx,
                name_string,
                host_fn_trampoline,
            );
            if function.is_null() {
                ffi::JSStringRelease(name_string);
                return Err(format!(
                    "jsc: JSObjectMakeFunctionWithCallback failed for '{name}'"
                ));
            }
            // KYVELIX-W454A: hidden marker object carrying the routing data
            // as private data (see HostFnData). Non-enumerable, read-only,
            // non-deletable; the trampoline reads it without any string
            // conversion or map lookup.
            let marker = host_fn_marker_string();
            let data = Box::into_raw(Box::new(HostFnData {
                shared: Arc::downgrade(&self.shared),
                entry: Arc::downgrade(entry),
                // KYVELIX-W477A: the name is only read by the opt-in slow-call
                // profiler; skip the per-host-fn allocation when it is off.
                name: if prof_enabled() {
                    name.to_string()
                } else {
                    String::new()
                },
            }));
            let marker_obj = ffi::JSObjectMake(
                self.shared.ctx,
                host_fn_marker_class(),
                data as *mut std::os::raw::c_void,
            );
            if marker_obj.is_null() {
                drop(Box::from_raw(data));
                ffi::JSStringRelease(name_string);
                return Err(format!("jsc: marker object creation failed for '{name}'"));
            }
            ffi::JSObjectSetProperty(
                self.shared.ctx,
                function,
                marker,
                ffi::object_as_value(marker_obj),
                ffi::kJSPropertyAttributeReadOnly
                    | ffi::kJSPropertyAttributeDontEnum
                    | ffi::kJSPropertyAttributeDontDelete,
                std::ptr::null_mut(),
            );
            // Publish on the global object first: the `length` fix below
            // addresses the function by its global name.
            let global = ffi::JSContextGetGlobalObject(self.shared.ctx);
            ffi::JSObjectSetProperty(
                self.shared.ctx,
                global,
                name_string,
                ffi::object_as_value(function),
                ffi::kJSPropertyAttributeNone,
                std::ptr::null_mut(),
            );
            ffi::JSStringRelease(name_string);
            // `length` (JSC leaves it 0 by default). The C API cannot set
            // it: a function's `length` is a non-writable own property
            // and `JSObjectSetProperty` is silently ignored (verified with
            // a probe against libjavascriptcoregtk-4.1 2.52.6). The
            // descriptor *is* `configurable: true`, so `Object.defineProperty`
            // from JS works — that is also how the QuickJS backend does it
            // (`shims.rs` `defineProperty_`).
            //
            // Rather than one `Object.defineProperty` eval per function
            // (a world registers ~186 of them, each compiling its own
            // script), the fix is **deferred and batched**: the
            // `(name, length)` pair is queued here and flushed as a single
            // eval at the next eval boundary (`flush_pending_lengths`).
            // That is ~1 MB and 185 fewer script compilations per world,
            // and the length is still correct before any page or prelude
            // script can observe it (they all run through an eval, which
            // flushes first).
            self.shared
                .pending_lengths
                .lock()
                .unwrap()
                .push((key, length));
            self.shared
                .pending_len_count
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Flush every queued host-fn `length` fix as **one** eval.
    ///
    /// Called at the top of `eval_inner`, so all pending fixes land before
    /// the caller's script (and before any prelude/page script) runs. The
    /// functions are addressed through `this[...]` (the eval's `this` is
    /// the global object) with each name embedded as a JSON string
    /// literal, so any name — including ones that are not valid
    /// identifiers — resolves correctly.
    fn flush_pending_lengths(&self) {
        if self.shared.pending_len_count.load(Ordering::Relaxed) == 0 {
            return;
        }
        let pending = std::mem::take(&mut *self.shared.pending_lengths.lock().unwrap());
        self.shared.pending_len_count.store(0, Ordering::Relaxed);
        if pending.is_empty() {
            return;
        }
        let names: Vec<String> = pending
            .iter()
            .map(|(name, _)| serde_json::to_string(&**name).unwrap_or_else(|_| "\"\"".to_string()))
            .collect();
        let lengths: Vec<String> = pending.iter().map(|(_, len)| len.to_string()).collect();
        let snippet = format!(
            "(function(names, lengths){{ for (var i = 0; i < names.length; i++) \
             Object.defineProperty(this[names[i]], 'length', {{ value: lengths[i], \
             writable: false, enumerable: false, configurable: true }}); }})(\
             [{names}], [{lengths}])",
            names = names.join(", "),
            lengths = lengths.join(", "),
        );
        // SAFETY: live context; the script/url strings are owned locally
        // and released afterwards. A malformed name cannot throw here
        // (every name is a JSON literal, and every function is already
        // published on the global), so the exception out-param is ignored.
        unsafe {
            let script = ffi::string_from_str(&snippet);
            let url = ffi::string_from_str("<host-fn-length-flush>");
            let global = ffi::JSContextGetGlobalObject(self.shared.ctx);
            let mut exc: ffi::JSValueRef = std::ptr::null();
            ffi::JSEvaluateScript(self.shared.ctx, script, global, url, 1, &mut exc);
            ffi::JSStringRelease(url);
            ffi::JSStringRelease(script);
        }
    }

    /// Install a lazily-initialized global property on the global object.
    ///
    /// Instead of evaluating `initializer` eagerly (which compiles and
    /// allocates its result immediately), a getter is installed on
    /// `globalThis[name]`. The getter evaluates `initializer` on first
    /// access, defines `name` as a plain data property (replacing the
    /// getter), and returns the value. Rarely-used globals never pay the
    /// compile/allocation cost unless the page actually touches them.
    ///
    /// `initializer` must be a JS expression that produces the value (it is
    /// evaluated as `({ get: function() { return (<initializer>); } })`).
    /// It may reference other globals — including other lazy ones — since
    /// getters fire on demand; circular dependencies will recurse.
    pub fn install_lazy_global(&self, name: &str, initializer: &str) -> Result<(), String> {
        // Strip a trailing `;` (and whitespace) from the initializer: it is
        // embedded inside `(...)` as an expression, so a trailing `;` would
        // be a syntax error.
        let initializer = initializer.trim_end_matches(';').trim();
        // JSON-escape the name for safe embedding in a JS string literal.
        let name_json = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_string());
        // The initializer is wrapped in a function so `this` is the global
        // object and the expression is evaluated in the right scope.
        let snippet = format!(
            "Object.defineProperty(this, {name}, {{ get: function() {{ \
             const value = ({initializer}); \
             Object.defineProperty(this, {name}, {{ value, writable: true, enumerable: true, configurable: true }}); \
             return value; }}, configurable: true }});",
            name = name_json,
            initializer = initializer,
        );
        // SAFETY: live context; the script/url strings are owned locally
        // and released afterwards. The initializer is caller-provided source;
        // if it throws, the getter throws on first access (not here).
        unsafe {
            let script = ffi::string_from_str(&snippet);
            let url = ffi::string_from_str("<jsc-lazy-global>");
            let global = ffi::JSContextGetGlobalObject(self.shared.ctx);
            let mut exc: ffi::JSValueRef = std::ptr::null();
            ffi::JSEvaluateScript(self.shared.ctx, script, global, url, 1, &mut exc);
            ffi::JSStringRelease(url);
            ffi::JSStringRelease(script);
            if !exc.is_null() {
                return Err(format!("jsc: failed to install lazy global '{name}'"));
            }
        }
        Ok(())
    }

    /// Install every `globalThis.NAME = EXPR` assignment in `source` as a
    /// lazy getter, so each initializer is compiled+allocated only on first
    /// access instead of at world creation.
    ///
    /// This is the per-world memory win: a 4 MB dom prelude that would cost
    /// ~37 MB to evaluate eagerly installs as ~224 lazy getters (a few KB)
    /// and pays the compile cost only for globals the page actually touches.
    /// Returns the number of lazy globals installed.
    ///
    /// Assignments are extracted from `globalThis.NAME = EXPR` and
    /// `if (typeof globalThis.NAME === 'undefined') { globalThis.NAME = EXPR; }`
    /// patterns. Multi-line initializers (classes, functions, object literals)
    /// are handled with brace/string/regex tracking.
    ///
    /// ## Atomicity (KYVELIX-W334A audit fix — fail closed)
    ///
    /// The call is the **atomic owner** of the lazy prelude: it evaluates the
    /// helper body first (the prelude's non-assignment code — the top-level
    /// helpers the initializers reference), then installs one getter per
    /// assignment. Every individual failure is logged with its name, and a
    /// single failure fails the whole call: every getter this call installed
    /// is deleted again (rollback), so a world can never keep a partial lazy
    /// prelude, and the caller's eager install path stays the fallback for a
    /// failed call. Set `KYVELIX_JSC_LAZY_PRELUDE=0` to force that fallback
    /// on every world (A/B measurement / rollback switch).
    ///
    /// KYVELIX-W345A: the eligibility verdict, the extracted assignments
    /// and the helper body are memoized per prelude source hash
    /// ([`crate::lazy_prelude_scan`]), so W334A's three per-world scans of
    /// the prelude (87–101 ms + ~10⁵ transient allocations each, measured
    /// by W344A §2.3 on the 4.05 MB dom prelude) run once per process. A
    /// reject verdict returns after one hash, and the caller's eager
    /// fallback pays nothing for the scan.
    pub fn install_lazy_globals_from_source(&self, source: &str) -> Result<usize, String> {
        if !lazy_prelude_enabled() {
            return Err(format!(
                "jsc: lazy prelude install disabled by {LAZY_PRELUDE_ENV}=0 \
                 (fail closed — install the prelude eagerly)"
            ));
        }
        // KYVELIX-W345A: the eligibility verdict (+ the parsed assignments
        // and helper body) is memoized per prelude source hash, so the
        // three scans W334A ran per world — extract, body, referenced
        // names, 87–101 ms and ~10⁵ transient allocations on the real
        // dom prelude (W344A §2.3) — run once per process. A reject
        // verdict skips straight to the caller's eager fallback.
        let scan = crate::lazy_prelude_scan(source);
        if scan.assignments.is_empty() {
            return Err(
                "jsc: no `globalThis.NAME = EXPR` assignments found — source is not a \
                 lazy-prelude shape (fail closed — install the prelude eagerly)"
                    .to_string(),
            );
        }
        if let Some(reason) = &scan.reject_reason {
            // The helper body reads the globals it would defer: rejecting
            // here costs one hash + memo hit, not a re-scan of the prelude.
            return Err(reason.clone());
        }
        let body = &scan.body;
        // The helper body must exist before any getter fires: initializers
        // reference the prelude's top-level helpers, and only the body
        // defines them. Same eval prologue as `JsContextHandle::eval`.
        // (The referenced-names check that used to run here is memoized in
        // the W345A scan above — same verdict, one process-wide scan.)
        if !body.trim().is_empty() {
            self.shared.refresh_limit();
            self.shared.deadline_fired.store(false, Ordering::SeqCst);
            self.shared.abort_fired.store(false, Ordering::SeqCst);
            if let Err(e) = self.eval_inner(body, "<jsc-lazy-prelude-body>") {
                return Err(format!(
                    "jsc: lazy prelude helper body failed to evaluate: {e} \
                     (fail closed — install the prelude eagerly)"
                ));
            }
        }
        let assignments = scan.assignments.as_slice();
        let mut installed: Vec<String> = Vec::with_capacity(assignments.len());
        let mut failures: Vec<(String, String)> = Vec::new();
        for (name, initializer) in assignments {
            match self.install_lazy_global(name, initializer) {
                Ok(()) => installed.push(name.clone()),
                Err(e) => {
                    tracing::warn!(
                        global = %name,
                        error = %e,
                        "jsc: lazy global install failed (prelude stays fail-closed)"
                    );
                    failures.push((name.clone(), e));
                }
            }
        }
        if !failures.is_empty() {
            // Roll back every getter this call installed: the world must be
            // exactly as it was before (no half-lazy prelude), so the
            // caller's eager install can rebuild it deterministically.
            let mut rolled_back = 0usize;
            for name in &installed {
                if self.delete_global_property(name).is_ok() {
                    rolled_back += 1;
                }
            }
            let failed_names: Vec<&str> = failures.iter().map(|(name, _)| name.as_str()).collect();
            return Err(format!(
                "jsc: {}/{} lazy globals failed (rolled back {}): {} — \
                 fail closed, install the prelude eagerly",
                failures.len(),
                assignments.len(),
                rolled_back,
                failed_names.join(", "),
            ));
        }
        // Optionally collect after install to reclaim the compile temporaries
        // of the getter-installation scripts themselves.
        if std::env::var_os("KYVELIX_JSC_GC_AFTER_PRELUDE").is_some() {
            jsc_collect_sync(self.shared.ctx);
        }
        Ok(installed.len())
    }

    /// KYVELIX-W361A — install a **lazy prelude unit** on this world.
    ///
    /// The per-assignment getter path
    /// ([`JscContext::install_lazy_globals_from_source`]) assumes a prelude
    /// is a list of independent `globalThis.NAME = EXPR` statements. The
    /// real dom prelude is not: it is one top-level
    /// `globalThis.Event = (function(){ …defines ~300 globals… })()`
    /// statement, so a getter on `Event` alone would leave `document`,
    /// `Element`, `navigator`, … `undefined` until that one name is
    /// touched — every page would break.
    ///
    /// This installer gates **every** global the deferred initializer
    /// defines (the memoized [`crate::LazyPreludeScan::triggers`] set plus
    /// the assignment's own name) behind one shared deferred evaluation:
    ///
    /// * the helper body (the prelude's non-assignment code) evaluates
    ///   eagerly, exactly like the per-assignment path;
    /// * a host fn is registered that, when called, evaluates the unit —
    ///   the large initializer(s) followed by the caller's `extras` (the
    ///   sources that must run *after* the deferred surface exists: the fp
    ///   prelude, canvas repair, the body-brand patch, …);
    /// * one small install script defines a getter/setter pair per gated
    ///   name. The getter runs the unit on first access (guarded by a flag
    ///   on the internal registry so the unit runs exactly once, and so the
    ///   initializer's own `typeof globalThis.X === 'undefined'` guards see
    ///   `undefined` instead of re-entering), the setter lets the unit's
    ///   `globalThis.X = …` assignments land as plain values, and after the
    ///   unit the getter materializes the requested name.
    ///
    /// A world that never touches a gated global (a script-less page)
    /// never compiles the multi-megabyte initializer: the per-world cost is
    /// the getters instead of the compiled prelude — the W334A per-world
    /// memory win, which the monolithic shape had made unreachable.
    ///
    /// Fail-closed: a helper-body failure, an install-script failure, or a
    /// non-lazy shape returns `Err` after rolling back every getter this
    /// call installed, and the caller installs the prelude eagerly.
    /// `KYVELIX_JSC_LAZY_PRELUDE=0` forces that fallback without a rebuild.
    /// A prelude whose initializers are all small (the synthetic test
    /// preludes) is rejected here on purpose — the per-assignment path is
    /// the better fit for it.
    ///
    /// Returns the number of gated globals.
    pub fn install_lazy_prelude_unit(
        &self,
        source: &str,
        extras: &[&str],
    ) -> Result<usize, String> {
        if !lazy_prelude_enabled() {
            return Err(format!(
                "jsc: lazy prelude unit disabled by {LAZY_PRELUDE_ENV}=0 \
                 (fail closed — install the prelude eagerly)"
            ));
        }
        let scan = crate::lazy_prelude_scan(source);
        if scan.assignments.is_empty() {
            return Err(
                "jsc: no `globalThis.NAME = EXPR` assignments found — source is not a \
                 lazy-prelude shape (fail closed — install the prelude eagerly)"
                    .to_string(),
            );
        }
        if let Some(reason) = &scan.reject_reason {
            return Err(reason.clone());
        }
        // Only a monolithic initializer needs the unit: small ones are
        // cheaper (and better tested) through the per-assignment path.
        let large: Vec<&(String, String)> = scan
            .assignments
            .iter()
            .filter(|(_, initializer)| initializer.len() >= LAZY_UNIT_MIN_INITIALIZER)
            .collect();
        if large.is_empty() {
            return Err(format!(
                "jsc: no lazy unit — every initializer is smaller than {LAZY_UNIT_MIN_INITIALIZER} B \
                 (use install_lazy_globals_from_source)"
            ));
        }
        // 1. The helper body must exist before any getter fires: the
        // initializers reference the prelude's top-level helpers, and only
        // the body defines them.
        if !scan.body.trim().is_empty() {
            self.shared.refresh_limit();
            self.shared.deadline_fired.store(false, Ordering::SeqCst);
            self.shared.abort_fired.store(false, Ordering::SeqCst);
            if let Err(e) = self.eval_inner(&scan.body, "<jsc-lazy-unit-body>") {
                return Err(format!(
                    "jsc: lazy prelude unit helper body failed to evaluate: {e} \
                     (fail closed — install the prelude eagerly)"
                ));
            }
        }
        // 2. The gated names: every global the deferred initializer defines
        // plus the large assignments' own names.
        let mut names: Vec<String> = scan.triggers.clone();
        for (name, _) in &large {
            if !names.iter().any(|n| n == name) {
                names.push(name.clone());
            }
        }
        if names.is_empty() {
            return Err(
                "jsc: lazy prelude unit has no gated globals (fail closed — install the \
                 prelude eagerly)"
                    .to_string(),
            );
        }
        // 3. The deferred unit, behind a host fn so the multi-megabyte
        // initializer is never compiled at install time (it is evaluated
        // from the Rust-side source on first access) and the install
        // script itself stays small.
        let seq = LAZY_UNIT_SEQ.fetch_add(1, Ordering::SeqCst);
        let host_name = format!("__kyvelix_lazy_unit_{seq}");
        let flag_key = format!("__kyLazyUnit{seq}");
        let settle_key = format!("__kySettle{seq}");
        let settle_for_fn = settle_key.clone();
        let unit_scan = std::sync::Arc::clone(&scan);
        let owned_extras: Vec<String> = extras.iter().map(|s| (*s).to_string()).collect();
        // KYVELIX-W697A: one `Arc<str>` of deferred-unit source per process
        // (memoized on the W345A scan) instead of rebuilding the ~4 MB
        // string inside every world's unit host fn.
        let unit_source: Arc<str> = unit_scan.lazy_unit_source();
        let unit_fn = move |ctx: &mut dyn crate::engine::JsContextHandle,
                            _args: &[Box<dyn crate::engine::JsValueHandle>]|
              -> Result<serde_json::Value, String> {
            let unit: &str = &unit_source;
            // KYVELIX-W454A: compile the unit through the process-wide
            // JSScript cache and evaluate the shared JSScript. W394A's
            // direct-eval fallback recompiled the ~4 MB unit in every world;
            // a pre-created JSScript evaluates correctly inside a host call
            // (verified), so the unit now compiles once per process and is
            // shared across worlds in the shared group.
            let jc = ctx
                .as_any()
                .downcast_ref::<JscContext>()
                .ok_or_else(|| "jsc: lazy unit host fn not on a JSC context".to_string())?;
            let cache = JscPreludeCache::shared();
            let bc = cache
                .get_or_compile(jc, unit, "<jsc-lazy-unit>")
                .map_err(|e| format!("jsc: lazy prelude unit compile failed: {e}"))?;
            bc.evaluate_script_with_source(jc, unit)
                .map_err(|e| format!("jsc: lazy prelude unit evaluation failed: {e}"))?;
            // Collapse any gated name the initializer did not define to its
            // pre-lazy descriptor BEFORE extras run. fp's __kyWhenGlobal
            // wraps getter globals; leaving our getters visible here made it
            // wrap them (repeatedly) and recurse on first access.
            let settle_js = format!(
                "(function(){{var I=globalThis[Symbol.for('kyvelix.internal')];var f=I&&I[{}];if(typeof f==='function')f.call(globalThis);}})()",
                serde_json::to_string(&settle_for_fn).unwrap_or_else(|_| "\"\"".to_string())
            );
            ctx.eval(&settle_js, "<jsc-lazy-unit-settle>")
                .map_err(|e| format!("jsc: lazy prelude unit settle failed: {e}"))?;
            let mut extras_unit = String::with_capacity(1 << 16);
            for extra in &owned_extras {
                extras_unit.push_str(extra);
                // Standalone sources: a `})()`-ending extra followed by
                // `(function…` must not parse as a call.
                extras_unit.push_str(";\n");
            }
            if !extras_unit.is_empty() {
                ctx.eval(&extras_unit, "<jsc-lazy-unit-extras>")
                    .map_err(|e| format!("jsc: lazy prelude unit extras failed: {e}"))?;
            }
            Ok(serde_json::Value::Null)
        };
        let unit_entry: Arc<JsonHostFn> = Arc::new(unit_fn);
        let unit_host = Arc::new(HostFnEntry::Json(unit_entry));
        let unit_key: Arc<str> = Arc::from(host_name.as_str());
        self.shared
            .host_fns
            .lock()
            .unwrap()
            .insert(unit_key.clone(), unit_host.clone());
        if let Err(e) = self.install_host_fn(&host_name, 0, &unit_host, unit_key) {
            self.shared
                .host_fns
                .lock()
                .unwrap()
                .remove(host_name.as_str());
            return Err(format!("jsc: lazy unit host fn install failed: {e}"));
        }
        // 4. One small install script: capture the host fn, hide it from
        // the global object, and gate every name.
        let names_json = serde_json::to_string(&names).unwrap_or_else(|_| "[]".to_string());
        let host_json = serde_json::to_string(&host_name).unwrap_or_else(|_| "\"\"".to_string());
        let key_json = serde_json::to_string(&flag_key).unwrap_or_else(|_| "\"\"".to_string());
        let settle_json = serde_json::to_string(&settle_key).unwrap_or_else(|_| "\"\"".to_string());
        let snippet = format!(
            "(function (names, hostName, flagKey, settleKey) {{\
             const SYM = Symbol.for('kyvelix.internal');\
             const reg = this[SYM] || (this[SYM] = Object.create(null));\
             const unit = this[hostName];\
             try {{ delete this[hostName]; }} catch (e) {{}}\
             const runUnit = function () {{\
               unit();\
               try {{ delete reg[settleKey]; }} catch (_) {{}}\
               try {{\
                 const b = reg.__kyGlobalBaseline;\
                 if (Array.isArray(b)) {{\
                   const have = Object.create(null);\
                   for (let i = 0; i < b.length; i++) have[b[i]] = 1;\
                   const ns = Object.getOwnPropertyNames(globalThis);\
                   for (let i = 0; i < ns.length; i++) {{\
                     const k = ns[i];\
                     if (!have[k] && k !== '__kyGlobalBaseline' && k.indexOf('__ky') !== 0) b.push(k);\
                   }}\
                 }}\
               }} catch (_) {{}}\
             }};\
             if (typeof reg.__kyvelix_load_document !== 'function') {{\
               const fwd = function () {{\
                 if (!reg[flagKey]) {{ reg[flagKey] = true; runUnit(); }}\
                 const fn = reg.__kyvelix_load_document;\
                 if (typeof fn === 'function' && fn !== fwd) return fn.apply(this, arguments);\
                 return '[]';\
               }};\
               reg.__kyvelix_load_document = fwd;\
             }}\
             const saved = Object.create(null);\
             const getters = Object.create(null);\
             for (const n of names) {{\
               const prev = Object.getOwnPropertyDescriptor(this, n);\
               if (prev) saved[n] = prev;\
               const getter = function () {{\
                 const r = this[SYM] || (this[SYM] = Object.create(null));\
                 if (!r[flagKey]) {{\
                   r[flagKey] = true;\
                   try {{ runUnit(); }} catch (e) {{ r[flagKey] = false; throw e; }}\
                 }}\
                 const p = saved[n];\
                 const d = Object.getOwnPropertyDescriptor(this, n);\
                 if (d && 'value' in d) return d.value;\
                 if (d && d.get === getter) {{\
                   if (p) Object.defineProperty(this, n, p);\
                   else Object.defineProperty(this, n, {{ value: undefined, writable: true, enumerable: true, configurable: true }});\
                   if (p) {{\
                     if ('value' in p) return p.value;\
                     if (typeof p.get === 'function') return p.get.call(this);\
                   }}\
                   return undefined;\
                 }}\
                 if (p) {{\
                   if ('value' in p) return p.value;\
                   if (typeof p.get === 'function') return p.get.call(this);\
                 }}\
                 return undefined;\
               }};\
               getters[n] = getter;\
               Object.defineProperty(this, n, {{\
                 configurable: true, enumerable: true,\
                 get: getter,\
                 set: function (v) {{\
                   Object.defineProperty(this, n, {{ value: v, writable: true, enumerable: true, configurable: true }});\
                 }}\
               }});\
             }}\
             reg[settleKey] = function () {{\
               for (const n of names) {{\
                 const g = getters[n];\
                 const d = Object.getOwnPropertyDescriptor(this, n);\
                 if (d && d.get === g) {{\
                   const p = saved[n];\
                   if (p) Object.defineProperty(this, n, p);\
                   else {{\
                     try {{ delete this[n]; }} catch (_) {{\
                       Object.defineProperty(this, n, {{ value: undefined, writable: true, enumerable: true, configurable: true }});\
                     }}\
                   }}\
                 }}\
               }}\
             }};\
           }}).call(this, {names}, {host}, {key}, {settle});",
            names = names_json,
            host = host_json,
            key = key_json,
            settle = settle_json,
        );
        self.shared.refresh_limit();
        self.shared.deadline_fired.store(false, Ordering::SeqCst);
        self.shared.abort_fired.store(false, Ordering::SeqCst);
        if let Err(e) = self.eval_inner(&snippet, "<jsc-lazy-unit-install>") {
            // Roll back: no half-lazy prelude, so the caller's eager
            // install rebuilds the world deterministically.
            let mut rolled_back = 0usize;
            for name in &names {
                if self.delete_global_property(name).is_ok() {
                    rolled_back += 1;
                }
            }
            let _ = self.delete_global_property(&host_name);
            self.shared
                .host_fns
                .lock()
                .unwrap()
                .remove(host_name.as_str());
            return Err(format!(
                "jsc: lazy prelude unit install failed ({e}; rolled back {rolled_back}/{} getters) — \
                 fail closed, install the prelude eagerly",
                names.len()
            ));
        }
        Ok(names.len())
    }

    /// Remove `name` from the global object — the rollback half of the
    /// fail-closed lazy install. The getters this module installs are
    /// `configurable: true` (both before and after they fire), so the delete
    /// succeeds; a failure is reported, never ignored silently.
    fn delete_global_property(&self, name: &str) -> Result<(), String> {
        let name_json = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_string());
        let snippet = format!("delete this[{name_json}];");
        // SAFETY: live context; the script/url strings are owned locally
        // and released afterwards.
        unsafe {
            let script = ffi::string_from_str(&snippet);
            let url = ffi::string_from_str("<jsc-lazy-global-rollback>");
            let global = ffi::JSContextGetGlobalObject(self.shared.ctx);
            let mut exc: ffi::JSValueRef = std::ptr::null();
            ffi::JSEvaluateScript(self.shared.ctx, script, global, url, 1, &mut exc);
            ffi::JSStringRelease(url);
            ffi::JSStringRelease(script);
            if !exc.is_null() {
                return Err(format!("jsc: failed to delete lazy global '{name}'"));
            }
        }
        Ok(())
    }

    /// Internal version of `run_jobs` that takes `&self` (all state is in `shared`).
    /// Used by `JscPreludeBytecode::install` which only has `&JscContext`.
    pub(crate) fn run_jobs_internal(&self) -> Result<usize, JsError> {
        // KYVELIX-WKA37: a drain is an engine call too (it runs page jobs).
        let _depth = EngineDepthGuard::enter();
        // KYVELIX-W488A: resolve any completed async host calls into JS
        // promises before forcing the microtask boundary. Fast path is one
        // atomic load when no async bridge is installed on this context.
        let _ = crate::async_host::pump_context_with(self.shared.ctx as usize, |code, file| {
            self.eval_inner(code, file)
                .map(|_| ())
                .map_err(|e| e.to_string())
        });
        // The C API has no job counter and no public drain entry point.
        // JSC drains the microtask queue at API-call boundaries, so an
        // evaluation forces the boundary: jobs queued by the last eval run
        // here, before the caller reads any state.
        //
        // KYVELIX-W733A: arming the group execution-time limit around an
        // EMPTY boundary eval was measured to STOP the checkpoint from
        // running in this JSC build: with the limit armed, `run_jobs` drained
        // nothing, so testharness callbacks never fired and WPT
        // html/dom/documents/dom-tree-accessors/nameditem-02.html reported
        // "zero sub-tests" (Regression, 3/3 deterministic, gone again with
        // the budget disabled). The navigation deadline is therefore also
        // enforced on the JS LANES that cdp dispatches (every eval is routed
        // through `eval_with_timeout(remaining)` — see `ky_nav_bounded_eval`).
        //
        // KYVELIX-W761A: the checkpoint IS bounded now, with the two changes
        // that make it safe (see `DEFAULT_JOB_PUMP_BUDGET_MS` in
        // `crate::jobs` for the mechanism and the measurements):
        //   * the boundary program is a non-empty statement (`";"`), not
        //     `""` — an empty program can short-circuit before JSC's
        //     `JSLockHolder`-destructor drain, which is exactly the
        //     "drained nothing" shape W733A hit;
        //   * the budget is armed through the per-context DEADLINE (the same
        //     field `eval_with_timeout` uses, proven to interrupt an
        //     in-progress drain: W761A cut a self-feeding promise chain at
        //     the nav deadline inside a script eval) and is never extended
        //     past an outer, earlier deadline.
        // Fail-open: a cut drain leaves the remaining jobs queued for the
        // next checkpoint (W716A's QuickJS contract) and reports `Ok(0)`.
        self.shared.deadline_fired.store(false, Ordering::SeqCst);
        let budget = self.arm_eval_budget(crate::jobs::job_pump_budget());
        let out = self.eval_inner(";", "jsc-run-jobs.js");
        drop(budget);
        match out {
            Ok(_) => Ok(0),
            Err(JsError::Timeout) | Err(JsError::Interrupted) => {
                crate::jobs::note_job_pump_budget_hit();
                Ok(0)
            }
            Err(e) => Err(e),
        }
    }

    /// KYVELIX-W761A: arm `budget` as this context's eval deadline for the
    /// dynamic extent of one engine call.
    ///
    /// This is the JSC half of the W716A watchdogs. Until W761A the JSC
    /// backend had **neither**: `crate::jobs::script_budget()` /
    /// `job_pump_budget()` were only ever armed by the QuickJS eval funnel
    /// (`Context::eval_value_ref` / `Context::run_jobs_inner`, both of which
    /// reach `RuntimeInner`), so on JSC a page script and the microtask
    /// checkpoint were unbounded. Measured (W761A, artifact `15ec2d19`,
    /// extraction, one fixture whose `DOMContentLoaded` handler starts a
    /// self-feeding promise chain): QuickJS cut the checkpoint at 15 009 ms
    /// (the W716A job budget) and the document reached `complete`; JSC ran
    /// at 99 % CPU for the whole 45 s cap with **0/6 `Runtime.evaluate`
    /// polls answered** and `readyState` never left the commit's DCL phase —
    /// `perf` stack: `JSC::VM::drainMicrotasks()` ← `JSC::runInternalMicrotask`
    /// ← `JSC::JSLockHolder::~JSLockHolder()` ← `JSEvaluateScript`.
    ///
    /// Semantics are `arm_deadline_at_most`'s (QuickJS): an already armed,
    /// EARLIER deadline (an explicit `eval_with_timeout`, the cdp navigation
    /// budget, a test runner) is never loosened, and the previous deadline is
    /// restored on every return path by the RAII guard.
    fn arm_eval_budget(&self, budget: Option<std::time::Duration>) -> Option<JscDeadlineGuard<'_>> {
        let budget = budget?;
        // KYVELIX-WKA37: a suspended (trusted install) context arms nothing —
        // re-arming here would defeat `suspend_watchdog` (the install's own
        // job-pump checkpoint runs inside the suspension).
        if self.shared.watchdog_suspended.load(Ordering::SeqCst) > 0 {
            return None;
        }
        let want = Instant::now() + budget;
        let prev = {
            let mut guard = self.shared.deadline.lock().unwrap();
            let prev = *guard;
            let deadline = match prev {
                Some(earlier) if earlier <= want => earlier,
                _ => want,
            };
            *guard = Some(deadline);
            prev
        };
        // Outside the lock: `refresh_limit` reads `deadline` itself.
        self.shared.refresh_limit();
        Some(JscDeadlineGuard {
            shared: &self.shared,
            prev,
        })
    }

    /// Internal version of `gc` that takes `&self`.
    ///
    /// KYVELIX-W461A: on a multi-world group a full synchronous collection
    /// scans every live world's heap while holding the group VM lock (cdp
    /// calls `gc()` at world settle and after every navigation commit, so
    /// 100 tabs × 2 full GCs on 25-world groups was the dominant stall).
    /// Use the exported Eden (young-generation) hook for those calls and run
    /// a full collection only every `KYVELIX_JSC_GC_FULL_EVERY` calls
    /// (default 16). Single-world groups keep the full collection.
    pub(crate) fn gc_internal(&self) {
        let live = self.shared.group.live.load(Ordering::Relaxed);
        let full_every = gc_full_every();
        let mut full = live <= 1 || full_every == 1;
        if !full && full_every > 0 {
            let n = self.shared.group.gc_calls.fetch_add(1, Ordering::Relaxed) + 1;
            full = n % full_every == 0;
        }
        // KYVELIX-W461A: capacity trigger — JSC's heap capacity does not
        // shrink on Eden collections, so run a full collection when the
        // group's capacity has grown more than `slack` above its live heap.
        if !full {
            let slack = gc_cap_slack_bytes();
            if slack > 0 {
                if let Some(h) = self.heap_stats() {
                    if h.heap_capacity > h.heap_size.saturating_add(slack) {
                        full = true;
                    }
                }
            }
        }
        if !full {
            let t = if prof_enabled() {
                Some(Instant::now())
            } else {
                None
            };
            if jsc_collect_eden(self.shared.ctx) {
                if let Some(t) = t {
                    let ns = t.elapsed().as_nanos() as u64;
                    prof_add(&P_EDENGC_NS, &P_EDENGC_N, Some(&P_EDENGC_MAX), ns);
                    if ns > 100_000_000 {
                        let (heap, cap) = self
                            .heap_stats()
                            .map(|h| (h.heap_size, h.heap_capacity))
                            .unwrap_or((0, 0));
                        eprintln!(
                            "[JSCPROF-SLOW] edengc {:.0}ms live={} groups={:?} heap={:.0}/{:.0}MB",
                            ns as f64 / 1e6,
                            live_context_count(),
                            group_live_counts(),
                            heap as f64 / (1024.0 * 1024.0),
                            cap as f64 / (1024.0 * 1024.0)
                        );
                    }
                }
                return;
            }
        }
        // SAFETY: live context.
        let t = if prof_enabled() {
            Some(Instant::now())
        } else {
            None
        };
        let (heap_before, cap_before) = if prof_enabled() {
            self.heap_stats()
                .map(|h| (h.heap_size, h.heap_capacity))
                .unwrap_or((0, 0))
        } else {
            (0, 0)
        };
        jsc_collect_sync(self.shared.ctx);
        if let Some(t) = t {
            let ns = t.elapsed().as_nanos() as u64;
            if ns > 100_000_000 {
                let (heap_after, cap_after) = self
                    .heap_stats()
                    .map(|h| (h.heap_size, h.heap_capacity))
                    .unwrap_or((0, 0));
                eprintln!(
                    "[JSCPROF-SLOW] fullgc-explicit {:.0}ms live={} groups={:?} heap={:.0}->{:.0}MB cap={:.0}->{:.0}MB",
                    ns as f64 / 1e6,
                    live_context_count(),
                    group_live_counts(),
                    heap_before as f64 / (1024.0 * 1024.0),
                    heap_after as f64 / (1024.0 * 1024.0),
                    cap_before as f64 / (1024.0 * 1024.0),
                    cap_after as f64 / (1024.0 * 1024.0)
                );
            }
        }
    }
}

/// KYVELIX-W334A — env kill switch for the lazy-global prelude path.
/// `KYVELIX_JSC_LAZY_PRELUDE=0` makes [`JscContext::install_lazy_globals_from_source`]
/// fail closed on every world, so production can measure the eager path
/// against the lazy path with one binary (and roll the rollout back without
/// a rebuild).
pub const LAZY_PRELUDE_ENV: &str = "KYVELIX_JSC_LAZY_PRELUDE";

/// Is the lazy prelude path enabled? (see [`LAZY_PRELUDE_ENV`]).
fn lazy_prelude_enabled() -> bool {
    match std::env::var_os(LAZY_PRELUDE_ENV) {
        None => true,
        Some(value) => {
            let value = value.to_string_lossy();
            !(value.is_empty()
                || value == "0"
                || value.eq_ignore_ascii_case("false")
                || value.eq_ignore_ascii_case("off")
                || value.eq_ignore_ascii_case("no"))
        }
    }
}

/// KYVELIX-W404A — env kill switch for the synchronous collection path.
///
/// The system JSC exports `JSSynchronousGarbageCollectForDebugging(ctx)`
/// (not in the public C headers, so it is resolved at runtime via `dlsym`;
/// see [`ffi::resolve_sync_gc`]), which performs a full `Heap::collectNow`
/// synchronously. The public `JSGarbageCollect` only calls
/// `Heap::reportAbandonedObjectGraph()` (an asynchronous hint), so closed
/// tabs retained their VM heap until some later world's GC.
///
/// Fail-safe: when the symbol is absent or `KYVELIX_JSC_SYNC_GC=0`, both
/// teardown and explicit `gc()` fall back to `JSGarbageCollect`. Set to a
/// falsey value to roll back to the old hint-only behaviour without a
/// rebuild.
pub const SYNC_GC_ENV: &str = "KYVELIX_JSC_SYNC_GC";

fn jsc_sync_gc_enabled() -> bool {
    match std::env::var_os(SYNC_GC_ENV) {
        None => true,
        Some(value) => {
            let value = value.to_string_lossy();
            !(value.is_empty()
                || value == "0"
                || value.eq_ignore_ascii_case("false")
                || value.eq_ignore_ascii_case("off")
                || value.eq_ignore_ascii_case("no"))
        }
    }
}

/// Run a full collection synchronously when the library exports the debug
/// hook; otherwise issue the public asynchronous hint. Returns whether the
/// synchronous path was used.
fn jsc_collect_sync(ctx: ffi::JSContextRef) -> bool {
    let t = if prof_enabled() {
        Some(Instant::now())
    } else {
        None
    };
    let used = if jsc_sync_gc_enabled() {
        static SYNC_FN: OnceLock<Option<ffi::JSSyncGarbageCollectFn>> = OnceLock::new();
        let func = *SYNC_FN.get_or_init(ffi::resolve_sync_gc);
        if let Some(func) = func {
            // SAFETY: `ctx` is a live context of the linked JSC library.
            unsafe { func(ctx) };
            true
        } else {
            // SAFETY: live context; fallback public async-hint entry point.
            unsafe { ffi::JSGarbageCollect(ctx) };
            false
        }
    } else {
        // SAFETY: live context; fallback public async-hint entry point.
        unsafe { ffi::JSGarbageCollect(ctx) };
        false
    };
    if let Some(t) = t {
        let ns = t.elapsed().as_nanos() as u64;
        prof_add(&P_FULLGC_NS, &P_FULLGC_N, Some(&P_FULLGC_MAX), ns);
        if ns > 100_000_000 {
            eprintln!(
                "[JSCPROF-SLOW] fullgc {:.0}ms live={} groups={:?}",
                ns as f64 / 1e6,
                live_context_count(),
                group_live_counts()
            );
        }
    }
    used
}

/// Does the linked JSC export the synchronous collection hook and is the
/// kill switch (`KYVELIX_JSC_SYNC_GC`) enabled? Diagnostic for tests/reports.
pub fn synchronous_gc_available() -> bool {
    static SYNC_FN: OnceLock<Option<ffi::JSSyncGarbageCollectFn>> = OnceLock::new();
    jsc_sync_gc_enabled() && SYNC_FN.get_or_init(ffi::resolve_sync_gc).is_some()
}

/// Number of live JSC worlds registered in the trampoline routing table.
/// Diagnostic used by the W404A close-cycle retention test (must return to
/// the root-world count after every tab closes).
pub fn live_context_count() -> usize {
    CONTEXTS.lock().unwrap().len()
}

/// KYVELIX-W361A — env kill switch for the teardown collection.
/// `KYVELIX_JSC_GC_ON_TEARDOWN=0` disables the `JSGarbageCollect` that
/// [`JscShared::drop`] runs before releasing a world, so the teardown
/// behaviour can be A/B-measured (and rolled back) without a rebuild.
pub const GC_ON_TEARDOWN_ENV: &str = "KYVELIX_JSC_GC_ON_TEARDOWN";

/// Should a world collect the shared VM before it is released? (see
/// [`GC_ON_TEARDOWN_ENV`] — default on.)
fn jsc_gc_on_teardown() -> bool {
    match std::env::var_os(GC_ON_TEARDOWN_ENV) {
        None => true,
        Some(value) => {
            let value = value.to_string_lossy();
            !(value.is_empty()
                || value == "0"
                || value.eq_ignore_ascii_case("false")
                || value.eq_ignore_ascii_case("off")
                || value.eq_ignore_ascii_case("no"))
        }
    }
}

/// KYVELIX-W461A — teardown full-GC batching interval (default 4).
/// `1` restores the W404A collect-on-every-close behaviour; `0` is treated
/// as `1`. Only applies while the group still has live worlds; the last
/// world of a group always collects.
pub const TEARDOWN_GC_EVERY_ENV: &str = "KYVELIX_JSC_TEARDOWN_GC_EVERY";

fn teardown_gc_every() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| match std::env::var_os(TEARDOWN_GC_EVERY_ENV) {
        Some(v) => v
            .to_string_lossy()
            .parse::<usize>()
            .ok()
            .unwrap_or(4)
            .max(1),
        None => 4,
    })
}

/// KYVELIX-W461A — env kill switch for the Eden (young-generation) GC path
/// used by explicit `gc()` on multi-world groups. Default on; `0` restores
/// the W404A full synchronous collection on every `gc()`.
pub const EDEN_GC_ENV: &str = "KYVELIX_JSC_EDEN_GC";

fn jsc_eden_gc_enabled() -> bool {
    match std::env::var_os(EDEN_GC_ENV) {
        None => true,
        Some(value) => {
            let value = value.to_string_lossy();
            !(value.is_empty()
                || value == "0"
                || value.eq_ignore_ascii_case("false")
                || value.eq_ignore_ascii_case("off")
                || value.eq_ignore_ascii_case("no"))
        }
    }
}

/// Run a synchronous Eden (young-generation) collection when the library
/// exports `JSSynchronousEdenCollectForDebugging`. Returns whether the Eden
/// path was used.
fn jsc_collect_eden(ctx: ffi::JSContextRef) -> bool {
    if !jsc_eden_gc_enabled() {
        return false;
    }
    static EDEN_FN: OnceLock<Option<ffi::JSSyncGarbageCollectFn>> = OnceLock::new();
    let func = *EDEN_FN.get_or_init(ffi::resolve_eden_gc);
    if let Some(func) = func {
        // SAFETY: `ctx` is a live context of the linked JSC library.
        unsafe { func(ctx) };
        return true;
    }
    false
}

/// KYVELIX-W461A — on a multi-world group, explicit `gc()` runs Eden GC and
/// only every Nth call performs a full synchronous collection (default 16;
/// `0` = never full while multi-world, `1` = always full). Single-world
/// groups always run the full collection (W404A semantics).
pub const GC_FULL_EVERY_ENV: &str = "KYVELIX_JSC_GC_FULL_EVERY";

fn gc_full_every() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| match std::env::var_os(GC_FULL_EVERY_ENV) {
        Some(v) => v.to_string_lossy().parse::<usize>().ok().unwrap_or(16),
        None => 16,
    })
}

/// KYVELIX-W461A — capacity slack (MB) above live heap that triggers a full
/// synchronous collection on a multi-world group. JSC's heap capacity does
/// not shrink on Eden collections, so without an occasional full GC the
/// group's RSS grows well past its live set. `0` disables the capacity
/// trigger (every-N only). Default 8 MB (W461A soak: 100-tab RSS
/// 1193→1144 MB at the same wall time vs 96 MB slack).
pub const GC_CAP_SLACK_ENV: &str = "KYVELIX_JSC_GC_CAP_SLACK_MB";

fn gc_cap_slack_bytes() -> u64 {
    static N: OnceLock<u64> = OnceLock::new();
    *N.get_or_init(|| match std::env::var_os(GC_CAP_SLACK_ENV) {
        Some(v) => v
            .to_string_lossy()
            .parse::<u64>()
            .ok()
            .unwrap_or(8)
            .saturating_mul(1024 * 1024),
        None => 8 * 1024 * 1024,
    })
}

/// KYVELIX-W334A — **runtime** backend check for the lazy prelude path.
///
/// Returns the concrete [`JscContext`] behind an engine-agnostic handle, or
/// `None` when the selected engine is not JavaScriptCore. A compile-time
/// `#[cfg(feature = "backend-jsc")]` gate is not sufficient: on a
/// `backend-jsc` build the selector still routes some worlds to QuickJS
/// (`--js-backend quickjs`, `--backend-map`, `memory`/`scale` profiles, or a
/// QuickJS fallback after a JSC failure), and JSC-only work — evaluating an
/// eager prelude body, installing lazy getters — must never run on them.
///
/// The intended call order is: downcast **first**, then evaluate the eager
/// prelude and install the lazy getters (or take the eager path).
pub fn jsc_context(handle: &dyn crate::engine::JsContextHandle) -> Option<&JscContext> {
    handle.as_any().downcast_ref::<JscContext>()
}

// SAFETY: see `JscRuntime`.
unsafe impl Send for JscContext {}
unsafe impl Sync for JscContext {}

impl JscContext {
    /// KYVELIX-WKA55: sliced evaluation with a native plateau probe.
    ///
    /// Mirrors [`JsContextHandle::eval_with_timeout`] (per-context deadline +
    /// group watchdog) but, while the eval runs, the group execution-time-limit
    /// callback polls `control`'s probe every `control.slice()` ms through the
    /// per-runtime poll handler. `Continue` keeps the eval running; `Plateau` /
    /// `Deadline` terminate it through JSC's watchdog path. See [`crate::slice`]
    /// for the contract.
    pub fn eval_sliced(
        &self,
        code: &str,
        filename: &str,
        ceiling: Option<std::time::Duration>,
        control: &crate::slice::SliceControl,
    ) -> crate::slice::SliceOutcome<Box<dyn JsValueHandle>, JsError> {
        use crate::slice::{SliceOutcome, SliceVerdict};
        self.shared.deadline_fired.store(false, Ordering::SeqCst);
        self.shared.abort_fired.store(false, Ordering::SeqCst);
        // KYVELIX-WKA108: lane-scoped cadence (see `crate::slice`) — the first
        // sliced unit of a navigation starts the probe clock and later scripts
        // keep it, so a lane of short scripts is still sampled.
        let _ = control.begin_lane();
        // KYVELIX-WKA108: save the caller's deadline and restore it on exit. A
        // sliced eval runs inside a lane whose caller already armed a stricter
        // bound (W723A / W761A); writing `None` on the way out would DELETE that
        // bound and let the rest of the lane run unbounded.
        let saved_deadline = *self.shared.deadline.lock().unwrap();
        if let Some(c) = ceiling {
            let want = Instant::now() + c;
            *self.shared.deadline.lock().unwrap() = Some(match saved_deadline {
                Some(p) if p < want => p,
                _ => want,
            });
        }
        // Save the current poll handler and install the slice probe for the
        // duration of THIS eval only.
        let saved = self.shared.poll_handler.lock().unwrap().clone();
        let ctl = control.clone();
        let probe_handler: Arc<dyn Fn() -> bool + Send + Sync> =
            Arc::new(move || ctl.poll_jsc());
        self.shared.set_poll_handler(Some(probe_handler));
        self.shared.refresh_limit();
        let r = self.eval_inner(code, filename);
        // Disarm the deadline and restore the caller's poll handler.
        *self.shared.deadline.lock().unwrap() = saved_deadline;
        self.shared.set_poll_handler(saved);
        self.shared.refresh_limit();
        match control.verdict() {
            Some(SliceVerdict::Plateau) => SliceOutcome::PlateauStopped,
            Some(SliceVerdict::Deadline) => SliceOutcome::DeadlineStopped,
            _ => match r {
                Ok(v) => SliceOutcome::Completed(v),
                Err(JsError::Timeout) | Err(JsError::Interrupted) => {
                    SliceOutcome::DeadlineStopped
                }
                Err(e) => SliceOutcome::Exception(e),
            },
        }
    }

    /// KYVELIX-WKA64: run one **trusted, engine-internal** source evaluation
    /// with the group watchdog suspended, after draining any VM termination an
    /// earlier watchdog tick left pending.
    ///
    /// This mirrors the WKA37 route ([`JscPreludeBytecode::install`] /
    /// [`JscPreludeBytecode::install_with_source`]). **Not wired into
    /// `JsEngine::install_prelude`**: WKA64 measured that applying it to the
    /// nested `<iframe>` realm install turns an intermittent `Interrupted`
    /// (2/6 reps) into a deterministic one (6/6) — see the note in
    /// `JscEngine::install_prelude`. Kept because the main-world / group-new
    /// call sites (`JscPreludeBytecode::install*`) rely on the same shape and
    /// a future wave needs one place to reason about it.
    #[allow(dead_code)]
    pub(crate) fn install_trusted(&self, source: &str, filename: &str) -> Result<(), JsError> {
        let _watchdog = self.shared.suspend_watchdog();
        // Absorb a termination that is already pending in the VM, then reset
        // the one-shot flags so THIS install decides its own outcome.
        let _ = self.eval_inner(";", "jsc-watchdog-preflight.js");
        self.shared.deadline_fired.store(false, Ordering::SeqCst);
        self.shared.abort_fired.store(false, Ordering::SeqCst);
        self.eval_inner(source, filename).map(|_| ())?;
        // Microtask checkpoint, exactly like the `JssPreludeBytecode` route.
        let _ = self.run_jobs_internal();
        Ok(())
    }

    /// KYVELIX-WKA81: evaluate a **compiled prelude script** in the main world
    /// with *exactly* the page-eval entry semantics of [`JscContextHandle::eval`]
    /// — the realm's own script budget armed, the one-shot watchdog flags
    /// reset, the guard's entry veto and memory window applied, pending host-fn
    /// `length` fixes landed — and then a microtask drain.
    ///
    /// Why not the WKA37/W404A trusted route (`suspend_watchdog` +
    /// `consume_pending_termination` + `JSScriptEvaluate`)? WKA81 measured that
    /// on the artifact: in **render** mode the group-limit suspension leaves a
    /// VM termination pending that the first `<iframe>` realm install observes
    /// as `Interrupted` ⇒ `[dom-prelude] split dom-prelude install failed:
    /// Interrupted` ⇒ the puppeteer `frame.childFrames` check times out (33/35
    /// instead of 34/35). Arming the realm budget instead (what the current
    /// source route does, and what WKA64 concluded is "strictly safer") keeps
    /// that path byte-identical while still installing the shared script.
    ///
    /// Allocation note: `JSScriptEvaluate` runs the group-cached
    /// `JSScriptRef`, so no per-world parse/compile of the 4.3 MB prelude.
    pub(crate) fn eval_compiled_prelude(
        &self,
        script: ffi::JSScriptRef,
        filename: &str,
    ) -> Result<(), JsError> {
        let t = if prof_enabled() {
            Some(Instant::now())
        } else {
            None
        };
        // A drain/install is an engine call too (see `ENGINE_DEPTH`).
        let _depth = EngineDepthGuard::enter();
        self.shared.refresh_limit();
        self.shared.deadline_fired.store(false, Ordering::SeqCst);
        self.shared.abort_fired.store(false, Ordering::SeqCst);
        // KYVELIX-WKA37: never loosen an already armed, earlier deadline.
        let budget = self.arm_eval_budget(crate::jobs::script_budget());
        let out = (|| -> Result<Box<dyn JsValueHandle>, JsError> {
            // KYVELIX-WKA13: refuse a world that already blew its budget, and
            // open this call's RSS window before any JS executes.
            if let Some(err) = self.shared.memory_entry_veto() {
                return Err(err);
            }
            let _mem_window = self.shared.enter_memory_window();
            self.flush_pending_lengths();
            // SAFETY: live context and script (the lease keeps the script
            // alive for this call); the exception out-param is checked.
            unsafe {
                let global = ffi::JSContextGetGlobalObject(self.shared.ctx);
                let mut exc: ffi::JSValueRef = std::ptr::null_mut();
                let result = ffi::JSScriptEvaluate(self.shared.ctx, script, global, &mut exc);
                self.finish_eval(result, exc)
            }
        })();
        drop(budget);
        if let Some(t) = t {
            let ns = t.elapsed().as_nanos() as u64;
            prof_add(&P_PRELUDE_NS, &P_PRELUDE_N, None, ns);
            if ns > 500_000_000 {
                eprintln!(
                    "[JSCPROF-SLOW] prelude-script {} {:.0}ms live={} groups={:?}",
                    filename,
                    ns as f64 / 1e6,
                    live_context_count(),
                    group_live_counts()
                );
            }
        }
        out.map(|_| ())
    }
}

impl JsContextHandle for JscContext {
    fn eval(&mut self, code: &str, filename: &str) -> Result<Box<dyn JsValueHandle>, JsError> {
        self.shared.refresh_limit();
        self.shared.deadline_fired.store(false, Ordering::SeqCst);
        self.shared.abort_fired.store(false, Ordering::SeqCst);
        // KYVELIX-W761A: the QuickJS eval funnel arms `crate::jobs::script_budget()`
        // on every eval (`Context::eval_value_ref`); JSC armed nothing, so a
        // page script (or a host-driven pump/settle eval) could spin forever
        // on this backend. Same budget, same "never loosen an outer deadline"
        // rule, same one-shot note — see `arm_eval_budget`.
        let budget = self.arm_eval_budget(crate::jobs::script_budget());
        let out = self.eval_inner(code, filename);
        drop(budget);
        if let Err(e) = &out {
            if matches!(e, JsError::Timeout) {
                crate::jobs::note_script_budget_hit(filename, code.len());
            }
        }
        out
    }

    fn eval_and_run_jobs(
        &mut self,
        code: &str,
        filename: &str,
    ) -> Result<Box<dyn JsValueHandle>, JsError> {
        let result = self.eval(code, filename)?;
        let _ = self.run_jobs();
        Ok(result)
    }

    fn eval_with_timeout(
        &mut self,
        code: &str,
        filename: &str,
        timeout: Duration,
    ) -> Result<Box<dyn JsValueHandle>, JsError> {
        self.shared.deadline_fired.store(false, Ordering::SeqCst);
        self.shared.abort_fired.store(false, Ordering::SeqCst);
        *self.shared.deadline.lock().unwrap() = Some(Instant::now() + timeout);
        self.shared.refresh_limit();
        let result = self.eval_inner(code, filename);
        // Disarm the deadline (a polling handler may stay armed).
        *self.shared.deadline.lock().unwrap() = None;
        self.shared.refresh_limit();
        result
    }

    fn run_jobs(&mut self) -> Result<usize, JsError> {
        self.run_jobs_internal()
    }

    fn gc(&mut self) {
        self.gc_internal();
    }

    fn register_fn(
        &mut self,
        name: &str,
        length: i32,
        f: Box<
            dyn Fn(
                    &mut dyn JsContextHandle,
                    &[Box<dyn JsValueHandle>],
                ) -> Result<serde_json::Value, String>
                + Send
                + Sync
                + 'static,
        >,
    ) -> Result<(), String> {
        let entry = Arc::new(HostFnEntry::Json(Arc::from(f)));
        // KYVELIX-W634A: the per-realm `host_fns` map key is interned — a page
        // registers the same ~186 names in every realm, so the `Arc<str>` is
        // shared instead of re-allocated per realm.
        let key: Arc<str> = crate::function::intern_host_fn_arc(name);
        self.shared
            .host_fns
            .lock()
            .unwrap()
            .insert(key.clone(), entry.clone());
        self.install_host_fn(name, length, &entry, key)
    }

    fn register_fn_js(
        &mut self,
        name: &str,
        length: i32,
        f: Box<
            dyn Fn(
                    &mut dyn JsContextHandle,
                    &[Box<dyn JsValueHandle>],
                ) -> Result<Box<dyn JsValueHandle>, String>
                + Send
                + Sync
                + 'static,
        >,
    ) -> Result<(), String> {
        let entry = Arc::new(HostFnEntry::Live(Arc::from(f)));
        // KYVELIX-W634A: interned per-realm map key (see `register_fn`).
        let key: Arc<str> = crate::function::intern_host_fn_arc(name);
        self.shared
            .host_fns
            .lock()
            .unwrap()
            .insert(key.clone(), entry.clone());
        self.install_host_fn(name, length, &entry, key)
    }

    fn global(&self) -> Box<dyn JsValueHandle> {
        // SAFETY: live context; the global object is a borrowed reference,
        // so the handle protects it.
        unsafe {
            let global = ffi::JSContextGetGlobalObject(self.shared.ctx);
            Box::new(JscValueHandle::new(
                self.shared.clone(),
                ffi::object_as_value(global),
            ))
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// -------------------------------------------------------------------
// Value handle
// -------------------------------------------------------------------

/// JSC value handle: a **protected** `JSValueRef` plus the context that
/// owns it. The protect is released on drop, which is what lets a value
/// outlive the call that produced it.
pub struct JscValueHandle {
    shared: Arc<JscShared>,
    value: ffi::JSValueRef,
    /// KYVELIX-W454A: borrowed handles (host-fn arguments) are rooted by the
    /// live JS call frame and skip the protect/unprotect pair.
    protected: bool,
}

impl JscValueHandle {
    /// Wrap `value`, protecting it for as long as this handle lives.
    fn new(shared: Arc<JscShared>, value: ffi::JSValueRef) -> Self {
        // SAFETY: `value` belongs to `shared.ctx`, which is alive (the Arc
        // keeps it so).
        unsafe { ffi::JSValueProtect(shared.ctx, value) };
        Self {
            shared,
            value,
            protected: true,
        }
    }

    /// Wrap a value that is already rooted by the caller's JS frame (host-fn
    /// arguments). No protect/unprotect.
    fn new_borrowed(shared: Arc<JscShared>, value: ffi::JSValueRef) -> Self {
        Self {
            shared,
            value,
            protected: false,
        }
    }

    /// The raw (protected) value behind this handle — backend-internal.
    pub fn raw_value(&self) -> ffi::JSValueRef {
        self.value
    }

    /// The raw context behind this handle — backend-internal.
    pub fn raw_ctx(&self) -> ffi::JSGlobalContextRef {
        self.shared.ctx
    }
}

impl Drop for JscValueHandle {
    fn drop(&mut self) {
        if self.protected {
            // SAFETY: `shared` is still alive (this struct holds an `Arc` to
            // it, and fields drop after `Drop::drop` returns).
            unsafe { ffi::JSValueUnprotect(self.shared.ctx, self.value) };
        }
    }
}

// SAFETY: see `JscRuntime`.
unsafe impl Send for JscValueHandle {}
unsafe impl Sync for JscValueHandle {}

impl JsValueHandle for JscValueHandle {
    fn to_json(&self) -> serde_json::Value {
        let mut seen = HashSet::new();
        value_to_json(&self.shared, self.value, 0, &mut seen)
    }

    fn to_display_string(&self) -> String {
        // SAFETY: live context, live value.
        unsafe { self.shared.display_string(self.value) }
    }

    fn type_tag(&self) -> &'static str {
        // SAFETY: live context, live value.
        let ty = unsafe { ffi::JSValueGetType(self.shared.ctx, self.value) };
        match ty {
            ffi::JSType::Undefined => "undefined",
            ffi::JSType::Null => "object", // null is "object" in CDP
            ffi::JSType::Boolean => "boolean",
            ffi::JSType::Number => "number",
            ffi::JSType::String => "string",
            ffi::JSType::Symbol => "symbol",
            ffi::JSType::BigInt => "bigint",
            ffi::JSType::Object => {
                // SAFETY: an object-typed value is a valid object handle.
                if unsafe {
                    ffi::JSObjectIsFunction(self.shared.ctx, self.value as ffi::JSObjectRef)
                } {
                    "function"
                } else {
                    "object"
                }
            }
        }
    }

    fn subtype(&self) -> Option<&'static str> {
        // SAFETY: live context, live value.
        unsafe {
            if ffi::JSValueIsNull(self.shared.ctx, self.value) {
                return Some("null");
            }
            if ffi::JSValueGetType(self.shared.ctx, self.value) != ffi::JSType::Object {
                return None;
            }
            if ffi::JSObjectIsFunction(self.shared.ctx, self.value as ffi::JSObjectRef) {
                return None;
            }
            if ffi::JSValueIsArray(self.shared.ctx, self.value) {
                return Some("array");
            }
            if self.shared.is_instance_of_global(self.value, "Error") {
                return Some("error");
            }
            if self.shared.is_instance_of_global(self.value, "Promise") {
                return Some("promise");
            }
            if self.shared.is_instance_of_global(self.value, "Date") {
                return Some("date");
            }
            if self.shared.is_instance_of_global(self.value, "RegExp") {
                return Some("regexp");
            }
            // KYVELIX-W383A: DOM nodes (Document nodeType 9, Element, ...)
            // report CDP subtype "node" like Chrome. Puppeteer's
            // evaluateHandle(() => document) relies on this to build an
            // ElementHandle (whose $eval/$ methods Frame.$eval calls).
            // Without it the document handle is a plain JSHandle and
            // page.$eval / page.click / page.type all fail.
            if self.shared.is_instance_of_global(self.value, "Node") {
                return Some("node");
            }
            match ffi::JSValueGetTypedArrayType(self.shared.ctx, self.value, std::ptr::null_mut()) {
                ffi::kJSTypedArrayTypeArrayBuffer => Some("arraybuffer"),
                ffi::kJSTypedArrayTypeNone => None,
                _ => Some("typedarray"),
            }
        }
    }

    fn to_remote_object(&self) -> RemoteObject {
        let object_type = self.type_tag().to_string();
        let subtype = self.subtype().map(str::to_string);
        let description = Some(self.to_display_string());
        // Primitives carry a JSON `value`; objects/functions do not (the
        // CDP caller asks for them by objectId, which this backend does
        // not implement yet).
        let value = match self.type_tag() {
            "undefined" => None,
            "object" | "function" => None,
            _ => Some(self.to_json()),
        };
        RemoteObject {
            object_type,
            subtype,
            description,
            value,
            object_id: None,
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Serialize a JS number the way Chrome's CDP does.
///
/// V8's JSON stringifier (and therefore Chrome's `Runtime.RemoteObject`
/// `value` field) emits integral numbers as JSON **integers** (`1`, not
/// `1.0`). Emitting every JSC number as an f64 made WebDriver consumers
/// that parse counts with `Value::as_i64()` (e.g. `crates/cdp/src/
/// webdriver.rs`'s `find_element` `.length` read) see `None` and answer
/// 404 "no such element" (KYVELIX-W359A root cause).
///
/// Integral doubles that fit i64/u64 exactly become integer JSON numbers;
/// everything else keeps the f64 encoding, and non-finite values keep the
/// tagged `unrepresentable` shape.
fn json_number(number: f64) -> serde_json::Value {
    use serde_json::{json, Value};
    // 2^63 / 2^64 are exactly representable; the strict `<` bounds keep the
    // `as` casts exact (float→int casts saturate, so `2^63 as i64` would
    // silently become `i64::MAX`).
    if number.is_finite() && number.fract() == 0.0 && number >= -9_223_372_036_854_775_808.0 {
        if number < 9_223_372_036_854_775_808.0 {
            return Value::from(number as i64);
        }
        if number < 18_446_744_073_709_551_616.0 {
            return Value::from(number as u64);
        }
    }
    serde_json::Number::from_f64(number).map_or_else(
        || json!({ "type": "number", "unrepresentable": number.to_string() }),
        Value::Number,
    )
}

/// Recursive value → JSON conversion, mirroring the QuickJS backend's
/// shape (depth limit, cycle detection by object identity).
fn value_to_json(
    shared: &JscShared,
    value: ffi::JSValueRef,
    depth: u32,
    seen: &mut HashSet<usize>,
) -> serde_json::Value {
    use serde_json::{json, Value};
    let ctx = shared.ctx;
    // SAFETY: live context and value for the whole walk.
    unsafe {
        match ffi::JSValueGetType(ctx, value) {
            ffi::JSType::Undefined => json!({ "type": "undefined" }),
            ffi::JSType::Null => Value::Null,
            ffi::JSType::Boolean => Value::Bool(ffi::JSValueToBoolean(ctx, value)),
            ffi::JSType::Number => {
                let number = ffi::JSValueToNumber(ctx, value, std::ptr::null_mut());
                json_number(number)
            }
            ffi::JSType::String => Value::String(shared.display_string(value)),
            ffi::JSType::Symbol => {
                json!({ "type": "symbol", "description": shared.display_string(value) })
            }
            ffi::JSType::BigInt => {
                json!({ "type": "bigint", "value": shared.display_string(value) })
            }
            ffi::JSType::Object => {
                if ffi::JSObjectIsFunction(ctx, value as ffi::JSObjectRef) {
                    return json!({ "type": "function", "description": shared.display_string(value) });
                }
                if depth >= MAX_JSON_DEPTH {
                    return json!({ "type": "object", "depth_limited": true });
                }
                let identity = value as usize;
                if !seen.insert(identity) {
                    return json!({ "type": "object", "circular": true });
                }
                let out = if ffi::JSValueIsArray(ctx, value) {
                    let object = value as ffi::JSObjectRef;
                    let length_name = ffi::string_from_str("length");
                    let length_value =
                        ffi::JSObjectGetProperty(ctx, object, length_name, std::ptr::null_mut());
                    ffi::JSStringRelease(length_name);
                    let length = if length_value.is_null() {
                        0
                    } else {
                        ffi::JSValueToNumber(ctx, length_value, std::ptr::null_mut()) as usize
                    };
                    // KYVELIX-W669A: same element bound as the QuickJS
                    // walker (`to_json_inner` caps at 10_000) so a
                    // `returnByValue` array serializes to the IDENTICAL
                    // shape on both backends and a pathological length can
                    // never blow the response up.
                    let count = length.min(MAX_JSON_ARRAY_ITEMS);
                    let mut items = Vec::with_capacity(count);
                    for index in 0..count {
                        let element = ffi::JSObjectGetPropertyAtIndex(
                            ctx,
                            object,
                            index as u32,
                            std::ptr::null_mut(),
                        );
                        if element.is_null() {
                            items.push(Value::Null);
                        } else {
                            items.push(value_to_json(shared, element, depth + 1, seen));
                        }
                    }
                    Value::Array(items)
                } else {
                    let object = value as ffi::JSObjectRef;
                    let names = ffi::JSObjectCopyPropertyNames(ctx, object);
                    let mut map = serde_json::Map::new();
                    if !names.is_null() {
                        let count = ffi::JSPropertyNameArrayGetCount(names);
                        for index in 0..count {
                            let name = ffi::JSPropertyNameArrayGetNameAtIndex(names, index);
                            let key = ffi::string_to_string(name);
                            let key_string = ffi::string_from_str(&key);
                            let property = ffi::JSObjectGetProperty(
                                ctx,
                                object,
                                key_string,
                                std::ptr::null_mut(),
                            );
                            ffi::JSStringRelease(key_string);
                            if !property.is_null() {
                                map.insert(key, value_to_json(shared, property, depth + 1, seen));
                            }
                        }
                        ffi::JSPropertyNameArrayRelease(names);
                    }
                    Value::Object(map)
                };
                seen.remove(&identity);
                out
            }
        }
    }
}

/// Parse a JSC `Error.stack` string into engine-agnostic frames.
///
/// JSC's format is one frame per line, `functionName@url:line:column`
/// (the function name may be empty for global/eval code). This is *not*
/// the V8 `at func (url:line:col)` shape, so the QuickJS parser is not
/// reusable here.
fn parse_stack(raw: &str) -> Vec<crate::engine::StackFrame> {
    let mut frames = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((name, location)) = line.rsplit_once('@') else {
            continue;
        };
        // `url:line:column` — split from the right so URLs containing
        // colons (http://…) survive.
        let mut parts = location.rsplitn(3, ':');
        let column = parts
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        let line_no = parts
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        let url = parts.next().unwrap_or(location).to_string();
        let function_name = if name.is_empty() {
            None
        } else {
            Some(name.to_string())
        };
        frames.push(crate::engine::StackFrame {
            function_name,
            url,
            line: line_no,
            column,
        });
    }
    frames
}

// -------------------------------------------------------------------
// Event loop
// -------------------------------------------------------------------

/// JSC event loop: a self-contained timer wheel.
///
/// The JSC C API has no event-loop integration (no public run-loop or
/// timer hooks), so — exactly like the V8 skeleton — this pumps the
/// engine-agnostic timers the host schedules through the seam. It is
/// reachable through `create_event_loop()` and stays functional instead
/// of silently dropping timers.
pub struct JscEventLoop {
    timers: Mutex<HashMap<u64, (Instant, Box<dyn FnOnce() + Send + 'static>)>>,
    next_timer_id: Mutex<u64>,
}

impl Default for JscEventLoop {
    fn default() -> Self {
        Self::new()
    }
}

impl JscEventLoop {
    pub fn new() -> Self {
        Self {
            timers: Mutex::new(HashMap::new()),
            next_timer_id: Mutex::new(1),
        }
    }
}

impl JsEventLoop for JscEventLoop {
    fn pump(&mut self) -> bool {
        let now = Instant::now();
        let mut due: Vec<Box<dyn FnOnce() + Send + 'static>> = Vec::new();
        {
            let mut timers = self.timers.lock().unwrap();
            let due_ids: Vec<u64> = timers
                .iter()
                .filter(|(_, (deadline, _))| *deadline <= now)
                .map(|(id, _)| *id)
                .collect();
            for id in due_ids {
                if let Some((_, callback)) = timers.remove(&id) {
                    due.push(callback);
                }
            }
        }
        let fired = !due.is_empty();
        for callback in due {
            callback();
        }
        fired
    }

    fn schedule_timer(&mut self, delay: Duration, callback: Box<dyn FnOnce() + Send + 'static>) {
        let id = {
            let mut next = self.next_timer_id.lock().unwrap();
            let id = *next;
            *next = next.wrapping_add(1);
            id
        };
        self.timers
            .lock()
            .unwrap()
            .insert(id, (Instant::now() + delay, callback));
    }

    fn cancel_timer(&mut self, handle: TimerHandle) {
        self.timers.lock().unwrap().remove(&handle.0);
    }

    fn wake(&self) {
        // No native loop to wake; `pump` is polled by the host.
    }
}

// -------------------------------------------------------------------
// Web API registry
// -------------------------------------------------------------------

/// Web API registry for the JSC backend.
///
/// Engine-agnostic by construction: it registers the same host functions
/// the QuickJS registry does, through the `JsContextHandle` seam (which
/// routes them into [`host_fn_trampoline`]).
#[derive(Debug, Default)]
pub struct JscWebApiRegistry;

impl WebApiRegistry for JscWebApiRegistry {
    fn register_all(&self, ctx: &mut dyn JsContextHandle) {
        let _ = ctx.register_fn(
            "__kyvelix_console_log",
            2,
            Box::new(|_ctx, _args| Ok(serde_json::json!(null))),
        );
        let _ = ctx.register_fn(
            "__kyvelix_timer_now",
            0,
            Box::new(|_ctx, _args| {
                Ok(serde_json::json!(std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as f64))
            }),
        );
        let _ = ctx.register_fn(
            "__kyvelix_pump_timers",
            0,
            Box::new(|_ctx, _args| Ok(serde_json::json!(null))),
        );
    }

    fn register(&self, ctx: &mut dyn JsContextHandle, api_name: &str) -> Result<(), String> {
        match api_name {
            "console" => {
                ctx.register_fn(
                    "__kyvelix_console_log",
                    2,
                    Box::new(|_ctx, _args| Ok(serde_json::json!(null))),
                )?;
            }
            "timers" => {
                ctx.register_fn(
                    "__kyvelix_timer_now",
                    0,
                    Box::new(|_ctx, _args| {
                        Ok(serde_json::json!(std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis()
                            as f64))
                    }),
                )?;
                ctx.register_fn(
                    "__kyvelix_pump_timers",
                    0,
                    Box::new(|_ctx, _args| Ok(serde_json::json!(null))),
                )?;
            }
            _ => return Err(format!("Unknown API: {}", api_name)),
        }
        Ok(())
    }

    fn api_names(&self) -> Vec<&'static str> {
        vec!["console", "timers", "fetch", "dom", "crypto", "webcrypto"]
    }
}

// ============================================================================
// JSC Bytecode Cache (KYVELIX-W369A)
// ============================================================================
//
// Implements a disk cache for JSC prelude bytecode. Since the public C API
// does not expose bytecode serialization (JS_ReadObject/JS_WriteObject
// equivalents), this implementation uses a two-tier approach:
//
// 1. In-memory: JSScriptRef objects (parsed scripts) cached per source hash.
//    Avoids re-parsing within a process.
//
// 2. On-disk: Source code cached with content-addressed keys. On cache hit,
//    recreates JSScriptRef from source (still requires parse, but avoids
//    source I/O). True bytecode serialization requires the private WebKit
//    API (generateBytecode/encodeCodeBlock/CachedBytecode) — see
//    `bytecode_shim.cpp` for the C++ shim that enables it when private
//    headers are available.
//
// The cache is fail-closed: any error falls back to direct source evaluation.

/// JSC-specific compiled prelude bytecode.
///
/// Holds either:
/// - A `JSScriptRef` for in-memory reuse (avoids re-parse)
/// - Serialized bytecode bytes (when private API shim is available)
/// - Falls back to source-only storage when bytecode serialization is unavailable
#[derive(Debug)]
pub struct JscPreludeBytecode {
    key: PreludeKey,
    filename: String,
    /// In-memory JSScriptRefs, one per context group (KYVELIX-W454A: a
    /// JSScriptRef is tied to its JSContextGroup; with the optional group
    /// pool each group compiles once and shares across its worlds).
    scripts: Mutex<Vec<(usize, Arc<JscScriptHandle>)>>,
    /// Serialized bytecode blob (from private API shim).
    /// Empty when bytecode serialization is not available.
    bytecode: Vec<u8>,
    /// Source code (fallback for disk cache and when bytecode unavailable).
    source: String,
}

/// RAII wrapper for JSScriptRef.
#[derive(Debug)]
struct JscScriptHandle {
    script: ffi::JSScriptRef,
    group: ffi::JSContextGroupRef,
}

impl JscScriptHandle {
    fn new(script: ffi::JSScriptRef, group: ffi::JSContextGroupRef) -> Self {
        Self { script, group }
    }
}

impl Drop for JscScriptHandle {
    fn drop(&mut self) {
        if !self.script.is_null() {
            unsafe { ffi::JSScriptRelease(self.script) };
        }
    }
}

/// KYVELIX-W404A — temporary ownership token for a script used by
/// [`JscPreludeBytecode::install`]: either the cached script (owned by the
/// `Arc<JscScriptHandle>` in the cache) or one freshly parsed for a
/// mismatched context group, released when the install returns.
enum ScriptLease {
    Borrowed(ffi::JSScriptRef),
    Owned(Arc<JscScriptHandle>),
}

impl ScriptLease {
    fn raw(&self) -> ffi::JSScriptRef {
        match self {
            ScriptLease::Borrowed(script) => *script,
            ScriptLease::Owned(handle) => handle.script,
        }
    }
}

// SAFETY: JSScriptRef is tied to a context group. We only use it from the
// thread that owns the group (same discipline as JscShared).
unsafe impl Send for JscScriptHandle {}
unsafe impl Sync for JscScriptHandle {}

impl JscPreludeBytecode {
    /// Compile `source` to a JSScriptRef and optionally serialize bytecode.
    ///
    /// Uses the JSScript C API for parsing (in-memory cache). When the
    /// `jsc-bytecode-shim` feature is enabled and the private API shim is
    /// linked, also serializes bytecode to `bytecode` field for disk caching.
    pub fn compile(ctx: &JscContext, source: &str, filename: &str) -> Result<Self, String> {
        let key = PreludeKey::of(source);
        Self::compile_with_key(ctx, source, filename, key)
    }

    /// KYVELIX-W477A: compile with an already-computed key (the cache
    /// resolved it via the per-source memo; avoids hashing the 4.1 MB dom
    /// prelude a second time on the first world).
    fn compile_with_key(
        ctx: &JscContext,
        source: &str,
        filename: &str,
        key: PreludeKey,
    ) -> Result<Self, String> {
        let group = ctx.shared.group.raw();

        // Create JSScriptRef from source (parses immediately).
        let script = unsafe {
            let url = ffi::string_from_str(filename);
            let src = ffi::string_from_str(source);
            let mut err_msg: ffi::JSStringRef = std::ptr::null_mut();
            let mut err_line: i32 = 0;
            let script =
                ffi::JSScriptCreateFromString(group, url, 1, src, &mut err_msg, &mut err_line);
            ffi::JSStringRelease(url);
            ffi::JSStringRelease(src);
            if !err_msg.is_null() {
                let msg = ffi::string_to_string(err_msg);
                ffi::JSStringRelease(err_msg);
                return Err(format!(
                    "jsc: prelude parse error at line {}: {}",
                    err_line, msg
                ));
            }
            if script.is_null() {
                return Err("jsc: JSScriptCreateFromString returned null".to_string());
            }
            script
        };

        let script_handle = Arc::new(JscScriptHandle::new(script, group));

        // TODO(KYVELIX-W369A): When `jsc-bytecode-shim` feature is enabled,
        // call the C++ shim to serialize bytecode here.
        // let bytecode = jsc_bytecode_encode(ctx.shared.ctx, source)?;
        let bytecode = Vec::new();

        // KYVELIX-W477A: never retain a second copy of the prelude source in
        // the process-wide cache (the dom prelude alone is ~4.1 MB). A new
        // group compiles its own JSScriptRef from the `source` argument that
        // `install_prelude` already carries (see `install_with_source`), so
        // the cache entry only holds the compiled script(s).
        Ok(Self {
            key,
            filename: filename.to_string(),
            scripts: Mutex::new(vec![(group as usize, script_handle)]),
            bytecode,
            source: String::new(),
        })
    }

    /// Rebuild from serialized bytecode (disk cache load).
    pub fn from_bytes(
        key: PreludeKey,
        bytecode: Vec<u8>,
        filename: impl Into<String>,
        source: String,
    ) -> Self {
        Self {
            key,
            filename: filename.into(),
            scripts: Mutex::new(Vec::new()),
            bytecode,
            source,
        }
    }

    /// Rebuild from source only (fallback when bytecode unavailable).
    pub fn from_source(key: PreludeKey, source: String, filename: impl Into<String>) -> Self {
        Self {
            key,
            filename: filename.into(),
            scripts: Mutex::new(Vec::new()),
            bytecode: Vec::new(),
            source,
        }
    }

    /// KYVELIX-W383A: can this prelude actually be evaluated? A compiled
    /// entry has a script; a source-built entry has non-empty source. A
    /// disk-loaded bytecode blob with no source (the format stores no
    /// source) and no script must NEVER be evaluated as an empty script.
    fn is_executable(&self) -> bool {
        !self.scripts.lock().map(|g| g.is_empty()).unwrap_or(true) || !self.source.is_empty()
    }

    /// Get or create a JSScriptRef for this prelude in the given context group.
    ///
    /// KYVELIX-W404A: a cache hit compiled against a *different* context
    /// group (the `KYVELIX_JSC_SHARED_GROUP=0` rollback mode) cannot be
    /// reused, so a fresh JSScriptRef is parsed. The caller owns that
    /// script — returning a bare pointer leaked one parsed script per tab
    /// in that mode — hence the explicit lease.
    fn get_or_create_script(
        &self,
        group: ffi::JSContextGroupRef,
        source: Option<&str>,
    ) -> Result<ScriptLease, String> {
        let key = group as usize;
        if let Ok(guard) = self.scripts.lock() {
            if let Some((_, handle)) = guard.iter().find(|(g, _)| *g == key) {
                return Ok(ScriptLease::Borrowed(handle.script));
            }
        }
        // KYVELIX-W383A: never turn missing source into an empty script —
        // that silently drops the whole prelude (window/document/timers).
        // KYVELIX-W477A: compiled cache entries retain no source; the caller
        // passes the source it already holds (install_prelude / lazy unit).
        let src_str = if !self.source.is_empty() {
            self.source.as_str()
        } else {
            source.unwrap_or("")
        };
        if src_str.is_empty() {
            return Err(format!(
                "jsc: prelude `{}` has no compiled script and no source (poisoned cache entry)",
                self.filename
            ));
        }
        // Create new script from source for this group.
        let script = unsafe {
            let url = ffi::string_from_str(&self.filename);
            let src = ffi::string_from_str(src_str);
            let mut err_msg: ffi::JSStringRef = std::ptr::null_mut();
            let mut err_line: i32 = 0;
            let script =
                ffi::JSScriptCreateFromString(group, url, 1, src, &mut err_msg, &mut err_line);
            ffi::JSStringRelease(url);
            ffi::JSStringRelease(src);
            if !err_msg.is_null() {
                let msg = ffi::string_to_string(err_msg);
                ffi::JSStringRelease(err_msg);
                return Err(format!(
                    "jsc: prelude parse error at line {}: {}",
                    err_line, msg
                ));
            }
            if script.is_null() {
                return Err("jsc: JSScriptCreateFromString returned null".to_string());
            }
            script
        };
        let handle = Arc::new(JscScriptHandle::new(script, group));
        if let Ok(mut guard) = self.scripts.lock() {
            if let Some((_, existing)) = guard.iter().find(|(g, _)| *g == key) {
                return Ok(ScriptLease::Borrowed(existing.script));
            }
            guard.push((key, handle));
            return Ok(ScriptLease::Borrowed(script));
        }
        Ok(ScriptLease::Owned(handle))
    }

    /// Evaluate the compiled JSScriptRef in `ctx` without draining jobs.
    /// KYVELIX-W454A: also used by the lazy-unit host fn (re-entrant call).
    fn evaluate_script(&self, ctx: &JscContext) -> Result<(), String> {
        self.evaluate_script_inner(ctx, None)
    }

    /// KYVELIX-W477A: evaluate with the source available for a group that has
    /// no compiled script yet (the cache entry no longer retains source).
    /// KYVELIX-W454A: also used by the lazy-unit host fn (re-entrant call).
    fn evaluate_script_with_source(&self, ctx: &JscContext, source: &str) -> Result<(), String> {
        self.evaluate_script_inner(ctx, Some(source))
    }

    fn evaluate_script_inner(&self, ctx: &JscContext, source: Option<&str>) -> Result<(), String> {
        let t = if prof_enabled() {
            Some(Instant::now())
        } else {
            None
        };
        // The source we can always fall back to (the caller's, else the one
        // this artifact carries).
        let fallback_src: &str = if !self.source.is_empty() {
            self.source.as_str()
        } else {
            source.unwrap_or("")
        };
        // KYVELIX-WKA37 (preventive): a NESTED install — the `<iframe>` realm
        // bootstrap, reached from the `__kyvelix_create_frame_context` host fn
        // — evaluates the source through `eval_inner`, i.e. byte-for-byte the
        // `KYVELIX_PRELUDE_CACHE=0` route. This JSC build refuses the cached
        // `JSScriptEvaluate` when the engine is re-entered from a host fn: it
        // raises the VM termination sentinel (`JavaScript execution
        // terminated.`), which is not a page error, and the realm was left
        // with a partial prelude (WPT `Document-base-url-not-live`, 3/3
        // Regression with the cache ON, 3/3 Pass with it off).
        if (engine_depth() > 0 || !jsc_prelude_cache_enabled()) && !fallback_src.is_empty() {
            // Absorb a VM termination left pending by an earlier watchdog tick
            // (it is one-shot: the first engine call raises and clears it), then
            // evaluate the source. If the very first attempt still sees the
            // sentinel, absorb again and retry once — a terminated call at
            // entry has executed nothing, and the prelude's own install guards
            // make a second full run safe (cdp's cache-off path has always
            // re-run it after a failed install).
            for attempt in 0..2 {
                let _ = ctx.eval_inner(";", "jsc-prelude-preflight.js");
                match ctx.eval_inner(fallback_src, &self.filename).map(|_| ()) {
                    Ok(()) => return Ok(()),
                    Err(e) => {
                        if attempt == 1 {
                            return Err(e.to_string());
                        }
                        if std::env::var_os("KYVELIX_JSC_WATCHDOG_TRACE").is_some() {
                            eprintln!("[WKA37] nested source install refused ({e}); retrying once");
                        }
                    }
                }
            }
            return Ok(());
        }
        // KYVELIX-WKA37: the cached-script path must enter the engine exactly
        // like `eval_inner` (the source path) does, or the two install paths
        // are not behaviour-identical: same entry veto, same memory window,
        // same one-shot watchdog flag reset, same sticky-OOM outcome. Before
        // this the cached path skipped all four, so a leftover `deadline_fired`
        // / VM termination from a previous drain surfaced as `Interrupted`
        // here while the source path recovered.
        ctx.shared.deadline_fired.store(false, Ordering::SeqCst);
        ctx.shared.abort_fired.store(false, Ordering::SeqCst);
        if let Some(err) = ctx.shared.memory_entry_veto() {
            return Err(err.to_string());
        }
        let _mem_window = ctx.shared.enter_memory_window();
        ctx.flush_pending_lengths();
        let group = ctx.shared.group.raw();
        let lease = self.get_or_create_script(group, source)?;
        let script = lease.raw();
        // SAFETY: live context and script; the exception out-param is checked.
        let mut out = unsafe {
            let global = ffi::JSContextGetGlobalObject(ctx.shared.ctx);
            let mut exc: ffi::JSValueRef = std::ptr::null_mut();
            let result = ffi::JSScriptEvaluate(ctx.shared.ctx, script, global, &mut exc);
            // Same outcome classification as the source path (`finish_eval`).
            ctx.finish_eval(result, exc).map(|_| ())
        };
        // KYVELIX-WKA37 (safety net): if the compiled script was refused,
        // consume the pending termination with a no-op eval and re-run the
        // same source through `eval_inner` — so a cached world can never
        // differ from an uncached one, whatever the engine does.
        if out.is_err() && !fallback_src.is_empty() {
            if std::env::var_os("KYVELIX_JSC_WATCHDOG_TRACE").is_some() {
                eprintln!(
                    "[WKA37] cached prelude eval refused ({:?}); recovering through the source path",
                    out.as_ref().err()
                );
            }
            let _ = ctx.eval_inner(";", "jsc-cached-script-recovery.js");
            ctx.shared.deadline_fired.store(false, Ordering::SeqCst);
            ctx.shared.abort_fired.store(false, Ordering::SeqCst);
            out = ctx
                .eval_inner(fallback_src, &self.filename)
                .map(|_| ());
        }
        out.map_err(|e| e.to_string())?;
        if let Some(t) = t {
            prof_add(
                &P_PRELUDE_NS,
                &P_PRELUDE_N,
                None,
                t.elapsed().as_nanos() as u64,
            );
        }
        Ok(())
    }

    /// Install the prelude into `ctx` by evaluating the JSScriptRef.
    ///
    /// KYVELIX-WKA37: the whole install (eval **and** its microtask
    /// checkpoint) runs with the group watchdog suspended — see
    /// [`JscShared::suspend_watchdog`]. Both the cached-script and the
    /// source-backed forms go through here, so the cache-on and cache-off
    /// worlds run the identical install.
    pub fn install(&self, ctx: &JscContext) -> Result<InstallMode, String> {
        let _watchdog = ctx.shared.suspend_watchdog();
        self.consume_pending_termination(ctx);
        self.evaluate_script(ctx)?;
        // Drain microtasks.
        let _ = ctx.run_jobs_internal();
        Ok(InstallMode::Bytecode)
    }

    /// KYVELIX-WKA81: install the **main world** from the group-cached
    /// compiled script with the page-eval entry semantics
    /// ([`JscContext::eval_compiled_prelude`]: realm budget armed, no
    /// group-watchdog suspension), which is what makes the 100-tab JSC soak
    /// affordable without regressing the nested `<iframe>` realm path.
    ///
    /// Falls back to the source route whenever the compiled artifact carries
    /// no script (disk-cache load), the cache is off, or `JSScriptEvaluate` is
    /// refused — so a world can never be left with a partial prelude.
    pub fn install_armed(&self, ctx: &JscContext, source: &str) -> Result<InstallMode, String> {
        let fallback_src: &str = if !self.source.is_empty() {
            self.source.as_str()
        } else {
            source
        };
        if fallback_src.is_empty() || !jsc_prelude_cache_enabled() {
            return self.install_with_source(ctx, source);
        }
        let group = ctx.shared.group.raw();
        let lease = self.get_or_create_script(group, Some(fallback_src))?;
        let script = lease.raw();
        match ctx.eval_compiled_prelude(script, &self.filename) {
            Ok(()) => {
                let _ = ctx.run_jobs_internal();
                // KYVELIX-WKA81: this JSC build can leave the VM termination
                // sentinel pending after a compiled-script run (it becomes
                // visible to the *next* engine call — a `<iframe>` realm's
                // prelude install then reports `Interrupted` and the realm is
                // left with a partial prelude; measured in render mode as
                // `[dom-prelude] split dom-prelude install failed: Interrupted`
                // + a puppeteer `frame.childFrames` timeout). Absorb it here
                // with a no-op eval — the same trick as
                // `consume_pending_termination` — so no later realm inherits a
                // termination this world produced.
                let _ = ctx.eval_inner(";", "jsc-prelude-settle.js");
                Ok(InstallMode::Bytecode)
            }
            Err(e) => {
                // Safety net (the same shape as `evaluate_script_inner`): the
                // compiled script was refused — absorb the pending VM
                // termination and run the identical source through the WKA37
                // route, so cache-on and cache-off can never diverge.
                if std::env::var_os("KYVELIX_JSC_WATCHDOG_TRACE").is_some() {
                    eprintln!("[WKA81] cached prelude install refused ({e}); recovering through the source path");
                }
                let _ = ctx.eval_inner(";", "jsc-cached-script-recovery.js");
                ctx.shared.deadline_fired.store(false, Ordering::SeqCst);
                ctx.shared.abort_fired.store(false, Ordering::SeqCst);
                ctx.eval_inner(fallback_src, &self.filename)
                    .map_err(|e| e.to_string())?;
                let _ = ctx.run_jobs_internal();
                Ok(InstallMode::Direct)
            }
        }
    }

    /// KYVELIX-W477A: install with the source available for a new group.
    pub fn install_with_source(
        &self,
        ctx: &JscContext,
        source: &str,
    ) -> Result<InstallMode, String> {
        let _watchdog = ctx.shared.suspend_watchdog();
        self.consume_pending_termination(ctx);
        self.evaluate_script_with_source(ctx, source)?;
        let _ = ctx.run_jobs_internal();
        Ok(InstallMode::Bytecode)
    }

    /// KYVELIX-WKA37: drain a VM termination that an earlier watchdog cut left
    /// pending.
    ///
    /// WebKit's termination state is per VM (≈ per context group) and sticky:
    /// a cut that happens inside the microtask drain JSC performs when an
    /// eval's `JSLockHolder` is released is invisible to the C API, so the
    /// **next** engine call is the one that observes `JavaScript execution
    /// terminated.`. When that next call is a `<iframe>` realm's prelude
    /// install, the install used to be reported as `Interrupted` and the realm
    /// was left with a partial prelude (the WPT `Document-base-url-not-live`
    /// regression). One no-op statement eval absorbs the sentinel; the flags
    /// are reset so the install's own outcome is decided by the install.
    fn consume_pending_termination(&self, ctx: &JscContext) {
        // Always run the no-op: a watchdog tick can leave the termination
        // pending in the VM without ever setting one of our flags (the tick
        // lands inside JSC's own microtask drain). The no-op eval raises and
        // clears it; its result is deliberately ignored.
        let _ = ctx.eval_inner(";", "jsc-watchdog-preflight.js");
        ctx.shared.deadline_fired.store(false, Ordering::SeqCst);
        ctx.shared.abort_fired.store(false, Ordering::SeqCst);
    }

    /// Get the bytecode bytes for disk storage.
    /// Returns the serialized bytecode if available, otherwise empty (source not stored on disk).
    fn disk_bytes(&self) -> &[u8] {
        &self.bytecode
    }
}

impl PreludeBytecode for JscPreludeBytecode {
    fn key(&self) -> crate::engine::PreludeKey {
        crate::engine::PreludeKey {
            hash: self.key.hash,
            source_len: self.key.source_len,
        }
    }

    fn bytecode_len(&self) -> usize {
        if !self.bytecode.is_empty() {
            self.bytecode.len()
        } else if !self.source.is_empty() {
            self.source.len()
        } else {
            // KYVELIX-W389A: shared-group compiled entries retain no source;
            // report the original source size so cache stats stay meaningful.
            self.key.source_len as usize
        }
    }

    fn filename(&self) -> &str {
        &self.filename
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// JSC-specific prelude cache statistics.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct JscPreludeCacheStats {
    pub entries: usize,
    pub bytes: usize,
    pub memory_hits: u64,
    pub disk_hits: u64,
    pub compiles: u64,
}

/// JSC-specific on-disk prelude blob cache (mirrors `PreludeDiskCache` but uses engine-agnostic `PreludeBytecode`).
struct JscPreludeDiskCache {
    dir: OnceLock<Option<PathBuf>>,
    resolve: Option<fn() -> Option<PathBuf>>,
    prefix: &'static str,
}

impl JscPreludeDiskCache {
    fn env(prefix: &'static str, resolve: fn() -> Option<PathBuf>) -> Self {
        Self {
            dir: OnceLock::new(),
            resolve: Some(resolve),
            prefix,
        }
    }

    fn pinned(dir: Option<PathBuf>, prefix: &'static str) -> Self {
        let lock = OnceLock::new();
        let _ = lock.set(dir);
        Self {
            dir: lock,
            resolve: None,
            prefix,
        }
    }

    fn dir(&self) -> Option<PathBuf> {
        if let Some(resolve) = self.resolve {
            return self.dir.get_or_init(resolve).clone();
        }
        self.dir.get().cloned().flatten()
    }

    /// JSC-specific file name generator (uses js_types::PreludeKey).
    fn jsc_file_name(prefix: &str, key: &PreludeKey) -> String {
        format!("{prefix}-blob-{}-{}.kyaot", key.hex(), key.source_len)
    }

    /// Load the blob published for `key`, verifying every header field.
    fn load(&self, key: &PreludeKey) -> DiskLoad {
        let Some(path) = self
            .dir()
            .map(|d| d.join(Self::jsc_file_name(self.prefix, key)))
        else {
            return DiskLoad::Miss;
        };
        let Ok(raw) = std::fs::read(&path) else {
            return DiskLoad::Miss;
        };
        match parse_disk_blob(&raw, key) {
            Some(blob) => DiskLoad::Hit(Arc::new(blob)),
            None => {
                let _ = std::fs::remove_file(&path);
                DiskLoad::Corrupt
            }
        }
    }

    /// Publish `blob` for `key`. Returns whether a file was written.
    ///
    /// KYVELIX-W383A: **source-only blobs are never written.** The disk
    /// format stores bytecode + filename, not source, so a blob with an
    /// empty `disk_bytes()` would reload as an empty script and poison
    /// every world (the W382A bug). With no bytecode serializer in this
    /// backend yet, the disk tier simply stays cold and every world
    /// compiles from source.
    fn store(&self, key: &PreludeKey, blob: &JscPreludeBytecode) -> bool {
        let bytecode_bytes = blob.disk_bytes();
        if bytecode_bytes.is_empty() {
            return false;
        }
        let Some(dir) = self.dir() else {
            return false;
        };
        let path = dir.join(Self::jsc_file_name(self.prefix, key));
        if path.exists() {
            return false;
        }
        let filename = blob.filename().as_bytes();
        let mut buf = Vec::with_capacity(DISK_HEADER_LEN + filename.len() + bytecode_bytes.len());
        buf.extend_from_slice(DISK_MAGIC);
        buf.extend_from_slice(&key.hash);
        buf.extend_from_slice(&key.source_len.to_le_bytes());
        buf.extend_from_slice(&(bytecode_bytes.len() as u64).to_le_bytes());
        buf.extend_from_slice(&blob_checksum(&bytecode_bytes).to_le_bytes());
        buf.extend_from_slice(&(filename.len() as u32).to_le_bytes());
        buf.extend_from_slice(filename);
        buf.extend_from_slice(&bytecode_bytes);
        if std::fs::create_dir_all(&dir).is_err() {
            return false;
        }
        let tmp = dir.join(format!(
            ".{}-blob-{}-{}.tmp",
            self.prefix,
            std::process::id(),
            key.hex()
        ));
        if std::fs::write(&tmp, &buf).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
            true
        } else {
            let _ = std::fs::remove_file(&tmp);
            false
        }
    }
}

/// How a disk lookup resolved.
#[derive(Debug, Clone)]
enum DiskLoad {
    Hit(Arc<JscPreludeBytecode>),
    Miss,
    Corrupt,
}

/// Verify and rebuild a blob from raw file bytes.
fn parse_disk_blob(raw: &[u8], key: &PreludeKey) -> Option<JscPreludeBytecode> {
    if raw.len() < DISK_HEADER_LEN || &raw[..8] != DISK_MAGIC {
        return None;
    }
    if raw[8..24] != key.hash[..] {
        return None;
    }
    if u64::from_le_bytes(raw[24..32].try_into().ok()?) != key.source_len {
        return None;
    }
    let bytecode_len = u64::from_le_bytes(raw[32..40].try_into().ok()?);
    let checksum = u64::from_le_bytes(raw[40..48].try_into().ok()?);
    let filename_len = u32::from_le_bytes(raw[48..52].try_into().ok()?) as usize;
    // KYVELIX-W383A: a JSC disk blob MUST carry bytecode. Source-only
    // blobs (bytecode_len == 0) were written by W370A–W382A and reload as
    // empty scripts, silently dropping window/document/timers. Rejecting
    // them here makes the loader treat them as corrupt and EVICT them.
    if bytecode_len == 0 {
        return None;
    }
    if bytecode_len > MAX_BLOB_BYTES || filename_len > MAX_FILENAME_BYTES {
        return None;
    }
    let body = (raw.len() - DISK_HEADER_LEN) as u64;
    if body != bytecode_len + filename_len as u64 {
        return None;
    }
    let filename =
        String::from_utf8(raw[DISK_HEADER_LEN..DISK_HEADER_LEN + filename_len].to_vec()).ok()?;
    let bytes = raw[DISK_HEADER_LEN + filename_len..].to_vec();
    if blob_checksum(&bytes) != checksum {
        return None;
    }
    Some(JscPreludeBytecode::from_bytes(
        *key,
        bytes,
        filename,
        String::new(),
    ))
}

/// KYVELIX-W454A: per-source memo for the prelude key + the *effective*
/// source (fp-prelude fix, and since W634A the dom-prelude compat trim).
///
/// Every world calls `compile_prelude` for the same dom/fp/console sources.
/// Recomputing `PreludeKey::of` (SipHash over the 4.1 MB dom prelude) and
/// re-running `fix_fp_lazy_prop_source` (which allocates a 206 KB copy of the
/// fp prelude) on every world cost ~1.6 ms + 206 KB of churn per world. The
/// memo keys on (pointer, length, sampled head/mid/tail bytes) so a recycled
/// allocation with different content misses; identical content hits.
///
/// KYVELIX-W634A: `effective` now also carries the W634A compatibility-tail
/// trim of the dom prelude (`prelude_split::compat_trim`), so the one-time
/// 4.18 MB rewrite is paid once per process and every realm reuses the same
/// `Arc<str>` — no per-realm rewrite, no per-realm copy.
struct SourceMemo {
    ptr: usize,
    len: usize,
    sample: u64,
    key: PreludeKey,
    effective: Option<Arc<str>>,
}

/// KYVELIX-W634A: only the dom prelude (4.18 MB) is large enough to pay the
/// compatibility-tail rewrite. The fp prelude (206 KB) keeps the existing
/// fp-only fix so its lazy-install semantics stay exactly as they are on JSC.
const JSC_COMPAT_TRIM_MIN_LEN: usize = 1_000_000;

static SOURCE_MEMO: LazyLock<Mutex<Vec<SourceMemo>>> = LazyLock::new(|| Mutex::new(Vec::new()));

fn source_sample(source: &str) -> u64 {
    let b = source.as_bytes();
    let n = b.len();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (n as u64);
    let mut take = |slice: &[u8]| {
        for &x in slice {
            h ^= x as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    };
    take(&b[..n.min(64)]);
    if n > 128 {
        let mid = n / 2;
        take(&b[mid - 32..mid + 32]);
    }
    take(&b[n.saturating_sub(64)..]);
    h
}

fn resolve_prelude_source(source: &str) -> (PreludeKey, Option<Arc<str>>) {
    let ptr = source.as_ptr() as usize;
    let len = source.len();
    let sample = source_sample(source);
    if let Ok(guard) = SOURCE_MEMO.lock() {
        if let Some(e) = guard
            .iter()
            .find(|e| e.ptr == ptr && e.len == len && e.sample == sample)
        {
            return (e.key, e.effective.clone());
        }
    }
    // KYVELIX-W432A: the fp prelude's lazy-property failure fix (a correctness
    // fix; a no-op for the dom prelude and any non-fp source).
    // KYVELIX-W634A: the dom prelude additionally takes the self-contained
    // compatibility-tail trim — the same behaviour-neutral rewrite the QuickJS
    // path has run since W385A/W392A, which this backend never applied, so
    // every JSC world and every `<iframe>` realm executed the untrimmed tail
    // (two full `globalThis` enumerations + 617 stub redefinitions).
    // Fail-closed: `compat_trim` returns `None` on any anchor mismatch.
    let effective = crate::prelude_split::fix_fp_lazy_prop_source(source)
        .map(Arc::<str>::from)
        .or_else(|| {
            if len >= JSC_COMPAT_TRIM_MIN_LEN {
                crate::prelude_split::compat_trim(source).map(Arc::<str>::from)
            } else {
                None
            }
        });
    let effective_src = effective.as_deref().unwrap_or(source);
    let key = PreludeKey::of(effective_src);
    if let Ok(mut guard) = SOURCE_MEMO.lock() {
        if guard.len() >= 16 {
            guard.remove(0);
        }
        guard.push(SourceMemo {
            ptr,
            len,
            sample,
            key,
            effective: effective.clone(),
        });
    }
    (key, effective)
}

/// KYVELIX-W541A: bounded in-memory JSC prelude cache (same entry/byte caps
/// as the QuickJS `PreludeCache`), LRU by access.
struct JscPreludeMem {
    lru: LruSlab<PreludeKey, Arc<JscPreludeBytecode>>,
    bytes: usize,
}

/// Process-wide JSC prelude bytecode cache.
pub struct JscPreludeCache {
    mem: Mutex<JscPreludeMem>,
    disk: JscPreludeDiskCache,
    stats: Mutex<JscPreludeCacheStats>,
}

impl Default for JscPreludeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl JscPreludeCache {
    pub fn new() -> Self {
        Self {
            mem: Mutex::new(JscPreludeMem {
                lru: LruSlab::default(),
                bytes: 0,
            }),
            disk: JscPreludeDiskCache::env(
                PRELUDE_PREFIX,
                crate::prelude_disk::resolve_prelude_dir,
            ),
            stats: Mutex::new(JscPreludeCacheStats::default()),
        }
    }

    pub fn with_disk_dir(disk_dir: Option<PathBuf>) -> Self {
        let disk = match disk_dir {
            Some(dir) => JscPreludeDiskCache::pinned(Some(dir), PRELUDE_PREFIX),
            None => {
                JscPreludeDiskCache::env(PRELUDE_PREFIX, crate::prelude_disk::resolve_prelude_dir)
            }
        };
        Self {
            mem: Mutex::new(JscPreludeMem {
                lru: LruSlab::default(),
                bytes: 0,
            }),
            disk,
            stats: Mutex::new(JscPreludeCacheStats::default()),
        }
    }

    pub fn shared() -> &'static JscPreludeCache {
        static SHARED: OnceLock<JscPreludeCache> = OnceLock::new();
        SHARED.get_or_init(JscPreludeCache::new)
    }

    pub fn stats(&self) -> JscPreludeCacheStats {
        self.stats.lock().map(|s| *s).unwrap_or_default()
    }

    /// Look up compiled prelude for `source` without compiling.
    pub fn lookup(&self, source: &str) -> Option<Arc<JscPreludeBytecode>> {
        // KYVELIX-W432A: JSC does not run the QuickJS table-lift pass, so the
        // fp-prelude lazy-property failure fix is applied here (fail-closed:
        // only the exact fp anchor is rewritten; every other source is used
        // verbatim). Key and compiled script both see the fixed source.
        // KYVELIX-W634A: the dom prelude additionally takes the
        // compatibility-tail trim (`prelude_split::compat_trim`), so the key
        // and the compiled script see the trimmed source.
        // KYVELIX-W454A: key + effective source are memoized per source (see
        // SOURCE_MEMO).
        let (key, _effective) = resolve_prelude_source(source);
        if let Some(hit) = self.mem_lookup(&key) {
            self.bump(|s| s.memory_hits += 1);
            return Some(hit);
        }
        // Try disk cache.
        match self.disk.load(&key) {
            DiskLoad::Hit(blob) => {
                // KYVELIX-W383A: defensive — a loaded blob with neither a
                // script nor source cannot be evaluated (would run empty
                // source). Treat as a miss instead of poisoning the map.
                if !blob.is_executable() {
                    return None;
                }
                self.bump(|s| s.disk_hits += 1);
                // Reconstruct JscPreludeBytecode from disk blob.
                let prelude = Arc::new(JscPreludeBytecode::from_bytes(
                    key,
                    blob.disk_bytes().to_vec(),
                    blob.filename().to_string(),
                    String::new(), // Source not stored in current disk format
                ));
                self.insert(Arc::clone(&prelude));
                Some(prelude)
            }
            DiskLoad::Miss | DiskLoad::Corrupt => None,
        }
    }

    /// Get compiled prelude for `source`, compiling on miss.
    pub fn get_or_compile(
        &self,
        ctx: &JscContext,
        source: &str,
        filename: &str,
    ) -> Result<Arc<JscPreludeBytecode>, String> {
        // KYVELIX-W432A: same fp-prelude failure-branch fix as `lookup`; the
        // compiled script must see the fixed source, not the raw one.
        // KYVELIX-W634A: and the dom prelude's compatibility-tail trim — the
        // compiled JSScript is what every realm evaluates, so it must be the
        // trimmed text.
        // KYVELIX-W454A: resolve key + effective source once (memoized)
        // instead of hashing the 4.1 MB dom prelude twice per world.
        let (key, effective) = resolve_prelude_source(source);
        let source = effective.as_deref().unwrap_or(source);
        if let Some(hit) = self.mem_lookup(&key) {
            if hit.is_executable() {
                self.bump(|s| s.memory_hits += 1);
                return Ok(hit);
            }
        }
        match self.disk.load(&key) {
            DiskLoad::Hit(blob) => {
                if blob.is_executable() {
                    self.bump(|s| s.disk_hits += 1);
                    let prelude = Arc::new(JscPreludeBytecode::from_bytes(
                        key,
                        blob.disk_bytes().to_vec(),
                        blob.filename().to_string(),
                        String::new(),
                    ));
                    self.insert(Arc::clone(&prelude));
                    return Ok(prelude);
                }
            }
            DiskLoad::Miss | DiskLoad::Corrupt => {}
        }
        let compiled = Arc::new(JscPreludeBytecode::compile_with_key(
            ctx, source, filename, key,
        )?);
        self.insert(Arc::clone(&compiled));
        // KYVELIX-W383A: publish to disk ONLY when real bytecode exists.
        // This backend has no bytecode serializer yet (`bytecode` is empty),
        // so source-only blobs must never be written — they cannot be
        // reloaded and previously poisoned every world.
        if !compiled.bytecode.is_empty() {
            self.disk.store(&compiled.key(), &compiled);
        }
        self.bump(|s| s.compiles += 1);
        Ok(compiled)
    }

    pub fn store(&self, prelude: Arc<JscPreludeBytecode>) {
        if !prelude.bytecode.is_empty() {
            self.disk.store(&prelude.key(), &prelude);
        }
        self.insert(prelude);
    }

    pub fn insert(&self, prelude: Arc<JscPreludeBytecode>) {
        let Ok(mut g) = self.mem.lock() else {
            return;
        };
        let key = prelude.key();
        let new_bytes = prelude.bytecode_len();
        if let Some(old) = g.lru.remove(&key) {
            g.bytes = g.bytes.saturating_sub(old.bytecode_len());
        }
        if new_bytes <= PRELUDE_CACHE_MAX_BYTES {
            while g.lru.len() >= PRELUDE_CACHE_MAX_ENTRIES
                || g.bytes.saturating_add(new_bytes) > PRELUDE_CACHE_MAX_BYTES
            {
                let Some((_, old)) = g.lru.pop_front() else {
                    break;
                };
                g.bytes = g.bytes.saturating_sub(old.bytecode_len());
            }
            g.bytes += new_bytes;
            g.lru.push_back(key, prelude);
        }
        let entries = g.lru.len();
        let bytes = g.bytes;
        drop(g);
        self.bump(|s| {
            s.entries = entries;
            s.bytes = bytes;
        });
    }

    fn mem_lookup(&self, key: &PreludeKey) -> Option<Arc<JscPreludeBytecode>> {
        let mut g = self.mem.lock().ok()?;
        let hit = g.lru.get(key).map(Arc::clone)?;
        g.lru.touch(key);
        Some(hit)
    }

    fn bump(&self, f: impl FnOnce(&mut JscPreludeCacheStats)) {
        if let Ok(mut guard) = self.stats.lock() {
            f(&mut guard);
        }
    }
}

/// Wrapper to make `Arc<JscPreludeBytecode>` implement `PreludeBytecode`.
struct JscPreludeBytecodeWrapper(Arc<JscPreludeBytecode>);

impl PreludeBytecode for JscPreludeBytecodeWrapper {
    fn key(&self) -> crate::engine::PreludeKey {
        self.0.key()
    }
    fn bytecode_len(&self) -> usize {
        self.0.bytecode_len()
    }
    fn filename(&self) -> &str {
        self.0.filename()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        // KYVELIX-W383A: must return the WRAPPER itself —
        // `jsc_install_prelude` downcasts to `JscPreludeBytecodeWrapper`.
        // Returning `self.0.as_any()` (the inner inner type) made every
        // install fail with "not from JSC backend".
        self
    }
}

/// Compile `source` through a JSC context, returning JscPreludeBytecode.
pub fn jsc_compile_prelude(
    ctx: &mut dyn JsContextHandle,
    source: &str,
    filename: &str,
) -> Option<Box<dyn PreludeBytecode>> {
    let jsc_ctx = ctx.as_any().downcast_ref::<JscContext>()?;
    let cache = JscPreludeCache::shared();
    cache
        .get_or_compile(jsc_ctx, source, filename)
        .ok()
        .map(|arc| Box::new(JscPreludeBytecodeWrapper(arc)) as Box<dyn PreludeBytecode>)
}

/// Install a JSC prelude bytecode into a context.
pub fn jsc_install_prelude(
    ctx: &mut dyn JsContextHandle,
    bytecode: &dyn PreludeBytecode,
    source: &str,
) -> Result<InstallMode, String> {
    let wrapper = bytecode
        .as_any()
        .downcast_ref::<JscPreludeBytecodeWrapper>()
        .ok_or_else(|| "PreludeBytecode is not from JSC backend".to_string())?;
    let jsc_ctx = ctx
        .as_any()
        .downcast_ref::<JscContext>()
        .ok_or_else(|| "Context is not from JSC backend".to_string())?;
    // KYVELIX-W383A: a disk-loaded blob has no source and (until the
    // bytecode shim lands) no script, so installing it would evaluate the
    // empty string and strip the prelude. Fall back to the caller's real
    // source instead.
    if !wrapper.0.is_executable() {
        // KYVELIX-W432A: the source fallback must evaluate the same fixed
        // fp-prelude source the compile path used (see JscPreludeCache).
        // KYVELIX-W634A: the effective source also carries the dom-prelude
        // compat trim, and `resolve_prelude_source` memoizes it — so this
        // fallback can never install a different prelude than the cache path.
        let (_, effective) = resolve_prelude_source(source);
        let source = effective.as_deref().unwrap_or(source);
        let fallback = JscPreludeBytecode::from_source(
            wrapper.0.key,
            source.to_string(),
            wrapper.0.filename.clone(),
        );
        return fallback.install(jsc_ctx);
    }
    // KYVELIX-W477A: the cache entry retains no source; pass the (fixed)
    // source so a group that has no compiled script yet can parse it.
    let (_, effective) = resolve_prelude_source(source);
    let src = effective.as_deref().unwrap_or(source);
    // KYVELIX-WKA81: the main-world install runs the **shared** compiled script
    // with the page-eval entry semantics (see `install_armed`); the trusted
    // `install_with_source` (group-watchdog suspension) is only the fallback.
    wrapper.0.install_armed(jsc_ctx, src)
}

/// Check if JSC prelude cache is enabled.
pub fn jsc_prelude_cache_enabled() -> bool {
    crate::snapshot::cache_enabled()
}

/// KYVELIX-WKA81: `KYVELIX_JSC_PRELUDE_SOURCE_INSTALL=1` forces the WKA37
/// always-source prelude install for **every** world (`JscEngine::install_prelude`).
///
/// Default is OFF: a page's main world installs the per-VM-group compiled
/// `JSScriptRef` (one shared compile per group instead of one per world —
/// WKA80 measured +66 % JSC RSS on the 100-tab soak with the always-source
/// route), while nested `<iframe>` realm installs keep taking the source route
/// unconditionally (`ENGINE_DEPTH > 0`), which is what WKA37's
/// `Document-base-url-not-live` fix depends on. This knob exists so the two
/// install routes can be A/B'd on one binary and so a rollback needs no build.
pub fn jsc_prelude_source_install() -> bool {
    match std::env::var("KYVELIX_JSC_PRELUDE_SOURCE_INSTALL") {
        Ok(v) => crate::gc::parse_flag(&v),
        Err(_) => false,
    }
}

/// Get JSC prelude cache stats.
pub fn jsc_prelude_cache_stats() -> Option<PreludeCacheStats> {
    let s = JscPreludeCache::shared().stats();
    Some(PreludeCacheStats {
        entries: s.entries,
        bytes: s.bytes,
        memory_hits: s.memory_hits,
        disk_hits: s.disk_hits,
        baked_hits: 0,
        compiles: s.compiles,
    })
}

#[cfg(test)]
mod w383a_tests {
    use super::*;

    /// KYVELIX-W383A: installing a disk-loaded blob with empty source (and
    /// no decoded script) must fall back to evaluating the real source,
    /// never the empty string.
    #[test]
    fn install_prelude_with_empty_source_falls_back_to_source() {
        let source = "globalThis.__w383a_install_fallback = 41 + 1;";
        let rt = JscRuntime::new();
        let mut ctx = rt.new_context_concrete().expect("ctx");
        let blob = JscPreludeBytecode::from_bytes(
            PreludeKey::of(source),
            vec![9, 9, 9],
            "dom-prelude.js",
            String::new(),
        );
        let wrapper = JscPreludeBytecodeWrapper(Arc::new(blob));
        let mut handle: &mut dyn JsContextHandle = &mut ctx;
        jsc_install_prelude(handle, &wrapper, source).expect("fallback install");
        let v = ctx
            .eval("String(globalThis.__w383a_install_fallback)", "probe.js")
            .expect("eval");
        assert_eq!(v.to_display_string(), "42");
    }
}

#[cfg(test)]
mod wka37_tests {
    use super::*;
    use std::time::Duration;

    /// KYVELIX-WKA37: a trusted, engine-internal prelude install must not be
    /// cut by an armed watchdog. The observed failure (WPT
    /// `Document-base-url-not-live`, cache ON only) was a frame realm whose
    /// install ran while the group execution-time limit was armed; the cut
    /// left `__kyDocBaseURL` uninstalled in that realm.
    ///
    /// An already-elapsed deadline is the strongest form of the state a cut
    /// leaves behind (the cut inside a microtask drain is invisible to the C
    /// API, so the next engine call is the one that observes it).
    #[test]
    fn wka37_install_suspends_an_elapsed_watchdog_deadline() {
        let source = "globalThis.__wka37_marker = 7;";
        let rt = JscRuntime::new();
        let mut ctx = rt.new_context_concrete().expect("ctx");
        *ctx.shared.deadline.lock().unwrap() =
            Some(Instant::now() - Duration::from_secs(1));
        ctx.shared.refresh_limit();
        let prelude = JscPreludeBytecode::from_source(
            PreludeKey::of(source),
            source.to_string(),
            "wka37.js",
        );
        prelude
            .install(&ctx)
            .expect("a trusted prelude install must not be cut by an armed watchdog");
        // The deadline is restored afterwards (a page eval is still cut) and it
        // did not fire during the install.
        assert!(
            ctx.shared.deadline.lock().unwrap().is_some(),
            "the suspended deadline must be restored on drop"
        );
        assert!(!ctx.shared.deadline_fired.load(Ordering::SeqCst));
        // Clear it and prove the install actually ran to completion.
        *ctx.shared.deadline.lock().unwrap() = None;
        ctx.shared.refresh_limit();
        let v = ctx
            .eval("String(globalThis.__wka37_marker)", "probe.js")
            .expect("eval");
        assert_eq!(v.to_display_string(), "7");
    }
}

/// KYVELIX-WKA64 (WKA66 fix spec) — the JSC memory guard's in-eval bound.
///
/// Pins the rule that fixed the last two genuine WPT regressions:
/// `Document-characterSet-normalization-1/-2` build **105 frame realms** and
/// legitimately peak at **1.79 GB RSS** (WKA22's guard-off control), above the
/// 1536 MiB per-eval burst budget. The burst bound is for a hostile
/// single-realm runaway; a multi-realm world must be bounded by the page
/// lifetime ceiling instead, or a legitimate frame-heavy page is terminated
/// (`[WKA37] jsc watchdog terminated (memory): … armed=2 window=2`).
#[cfg(test)]
mod wka64_guard_bound_tests {
    use super::*;
    use crate::engine::{JsEngine, JsRuntimeHandle, RuntimeOptions};

    /// Operator overrides change the shipped budgets; the assertions below are
    /// about the shipped default, so skip when one is set (same convention as
    /// the WKA22 unit tests in `crate::mem_guard`).
    fn operator_override() -> bool {
        std::env::var_os("KYVELIX_JS_MEMORY_LIMIT_MB").is_some()
            || std::env::var_os("KYVELIX_JSC_MEMORY_LIFETIME_MB").is_some()
            || std::env::var_os("KYVELIX_JS_MEMORY_GUARD_JSC").is_some()
    }

    /// A single-realm world keeps the per-eval burst budget; as soon as a
    /// second realm lives in the group (a frame-heavy page) the bound becomes
    /// the page lifetime ceiling.
    #[test]
    fn wka64_multi_realm_uses_the_lifetime_ceiling() {
        if operator_override() {
            return;
        }
        let engine = match JscEngine::new() {
            Ok(e) => e,
            Err(e) => {
                eprintln!("WKA64: skipping JSC guard-bound test (engine unavailable: {e})");
                return;
            }
        };
        let rt = match engine.new_runtime(RuntimeOptions::default()) {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("WKA64: skipping JSC guard-bound test (runtime unavailable: {e})");
                return;
            }
        };
        let ctx1 = rt.new_context().expect("ctx1");
        let shared = jsc_context(&*ctx1).expect("jsc context").shared.clone();
        assert!(
            shared.memory_limit > 0,
            "the JSC memory guard must be ON by default (WKA22)"
        );
        assert_eq!(
            shared.memory_rss_limit(),
            shared.memory_limit,
            "a single-realm world must stay on the per-eval burst budget"
        );
        let _ctx2 = rt.new_context().expect("ctx2");
        assert!(
            shared.group.live.load(Ordering::SeqCst) > 1,
            "two live worlds expected in the runtime's group"
        );
        assert_eq!(
            shared.memory_rss_limit(),
            shared.memory_lifetime_limit,
            "a multi-realm world must be bounded by the page lifetime ceiling"
        );
        assert!(
            shared.memory_lifetime_limit > shared.memory_limit,
            "the lifetime ceiling ({} B) must exceed the burst budget ({} B)",
            shared.memory_lifetime_limit,
            shared.memory_limit
        );
    }

    /// An explicit `RuntimeOptions::memory_limit` is enforced exactly as given
    /// (both bounds equal), so the multi-realm rule can never loosen an
    /// embedder's strict cap — including the WKA13 hostile-input fixture.
    #[test]
    fn wka64_explicit_budget_is_never_loosened() {
        let engine = match JscEngine::new() {
            Ok(e) => e,
            Err(_) => return,
        };
        let budget = 64usize * 1024 * 1024;
        let rt = match engine.new_runtime(RuntimeOptions {
            memory_limit: Some(budget),
            ..Default::default()
        }) {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("WKA64: skipping JSC explicit-budget test (runtime unavailable: {e})");
                return;
            }
        };
        let _a = rt.new_context().expect("a");
        let b = rt.new_context().expect("b");
        let shared = jsc_context(&*b).expect("jsc context").shared.clone();
        assert!(
            shared.group.live.load(Ordering::SeqCst) > 1,
            "two live worlds expected in the runtime's group"
        );
        assert_eq!(
            shared.memory_rss_limit(),
            budget as u64,
            "an explicit per-runtime budget must be enforced as given"
        );
    }
}
