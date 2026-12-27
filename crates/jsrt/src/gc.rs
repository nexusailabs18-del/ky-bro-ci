//! GC tuning (wave-62) — knobs for the QuickJS collector.
//!
//! Page contexts are short-lived and the collector is threshold-driven, so
//! the default lifecycle pays for a cycle-collection pause in the middle of
//! a parse that buys nothing: the whole world dies at commit anyway. These
//! knobs let an operator trade pause latency for teardown promptness
//! without touching code.
//!
//! Defaults (no `KYVELIX_GC_*` variable set):
//!
//! - **`KYVELIX_GC_ON_DROP` is ON by default** — one `JS_RunGC` runs when a
//!   `Context` is dropped (verified safe in wave-60: `JsContextHandle::gc()`
//!   already runs after each commit, so the teardown pass has little left to
//!   mark; it exists for contexts that die on a long-lived runtime, e.g.
//!   per-frame realms and `Page.createIsolatedWorld` worlds). `0` disables.
//! - **The GC threshold defaults to [`DEFAULT_GC_THRESHOLD`]** (1 MiB), not
//!   QuickJS's 256 KiB shell default: a browser world carries a multi-MiB
//!   live set (the shim prelude alone instantiates ~24K functions/classes),
//!   and 256 KiB makes the collector fire repeatedly *during* prelude
//!   install / HTML parse, where every pass marks a growing live set and
//!   frees nothing. 1 MiB keeps the worst-case uncollected garbage bounded
//!   to ~1 MiB per runtime while removing those mid-parse pauses.
//! - **The memory limit is unchanged** — `RuntimeOptions::memory_limit`
//!   (512 MiB for `Runtime::new()`; the engine path now applies its own
//!   1 GiB budget by default, see `runtime::engine_default_memory_limit`
//!   and the WKA13 note below).
//!
//! | variable               | effect                                          | default |
//! | ---------------------- | ----------------------------------------------- | ------- |
//! | `KYVELIX_GC_MEM_LIMIT` | `JS_SetMemoryLimit` (bytes; `0` = unlimited)     | unset → `RuntimeOptions::memory_limit` |
//! | `KYVELIX_JS_MEMORY_LIMIT_MB` | engine-path budget in MiB (`0` = unlimited) | unset → 1024 (WKA13) |
//! | `KYVELIX_GC_THRESHOLD` | `JS_SetGCThreshold` (bytes of growth per GC)     | unset → [`DEFAULT_GC_THRESHOLD`] (1 MiB) |
//! | `KYVELIX_GC_ON_DROP`   | one `JS_RunGC` when a `Context` is dropped       | on (`0` disables) |
//!
//! The two runtime-level knobs are read when a runtime is created (cold
//! path) and win over the per-runtime option; the drop-time pass is cached
//! on first use because it runs on the teardown path.

use std::sync::OnceLock;

use crate::ffi;
use crate::runtime::Runtime;

/// Default GC threshold: 1 MiB of heap growth between automatic
/// collections.
///
/// QuickJS's own default is 256 KiB (a shell-sized number). A browser world
/// installs a multi-MiB shim prelude and then parses/executes page scripts;
/// with 256 KiB the cycle collector fires repeatedly mid-install, each pass
/// marking a growing live set and freeing nothing (QuickJS resets the
/// threshold to 1.5x live after every pass, so instantiating a ~3 MiB world
/// from a 256 KiB floor costs ~7 collection passes; a 1 MiB floor costs
/// ~4). 1 MiB removes those pauses while bounding retained garbage to
/// ~1 MiB per runtime — negligible next to the ~7 MiB live world, and
/// reclaimed in full by the teardown pass (`KYVELIX_GC_ON_DROP`) or the
/// next collection. Override with `KYVELIX_GC_THRESHOLD` (bytes).
pub const DEFAULT_GC_THRESHOLD: usize = 1024 * 1024;

// Additional QuickJS C API symbols not yet exposed by the `quickjs_ng` FFI
// crate. Declared here to keep the change local to jsrt; both are `JS_EXTERN`
// in the vendored `csrc/quickjs.h` and link from the same static library.
extern "C" {
    fn JS_SetGCThreshold(rt: *mut ffi::JSRuntime, gc_threshold: usize);
    fn JS_GetGCThreshold(rt: *mut ffi::JSRuntime) -> usize;
}

/// `KYVELIX_GC_MEM_LIMIT` — hard heap cap in bytes (`0` = unlimited).
/// Read at runtime creation; wins over `RuntimeOptions::memory_limit`.
pub fn memory_limit() -> Option<usize> {
    env_value("KYVELIX_GC_MEM_LIMIT").and_then(|v| parse_bytes(&v))
}

/// `KYVELIX_GC_THRESHOLD` — bytes of heap growth between automatic
/// collections. `0` is ignored: it would collect on every allocation.
/// `None` (unset) means "use [`DEFAULT_GC_THRESHOLD`]".
pub fn gc_threshold() -> Option<usize> {
    env_value("KYVELIX_GC_THRESHOLD")
        .and_then(|v| parse_bytes(&v))
        .filter(|threshold| *threshold != 0)
}

/// The GC threshold a fresh runtime gets: the env override when set,
/// otherwise [`DEFAULT_GC_THRESHOLD`].
pub fn effective_gc_threshold() -> usize {
    gc_threshold().unwrap_or(DEFAULT_GC_THRESHOLD)
}

/// KYVELIX-W470A — adaptive explicit GC for the engine-trait `gc()` path
/// (cdp's post-commit collection). When a collection frees < 0.5% of the
/// heap, the next 3 explicit collections are skipped (bounded by heap
/// growth < 50% since the last collection; QuickJS's own threshold-driven
/// collector still bounds the heap to 1.5x live). `KYVELIX_QJS_GC_ADAPTIVE=0`
/// disables. Public `Context::gc()` (tests, `$262.gc()`) always collects.
pub fn adaptive_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| match env_value("KYVELIX_QJS_GC_ADAPTIVE") {
        Some(value) => parse_flag(&value),
        None => true,
    })
}

/// `KYVELIX_GC_ON_DROP` — run one `JS_RunGC` when a context is dropped.
/// Default on; `0` (or empty) disables. Cached: the teardown path reads it
/// once per process.
pub fn run_gc_on_drop() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| match env_value("KYVELIX_GC_ON_DROP") {
        Some(value) => parse_flag(&value),
        None => true,
    })
}

/// Parse a byte-count env value (decimal). `None` when unset, empty or not
/// a number. `0` is a meaningful value for the memory limit (unlimited).
pub fn parse_bytes(value: &str) -> Option<usize> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed.parse::<usize>().ok()
}

/// Parse a boolean env value: `0` and empty are false, anything else true
/// (the `KYVELIX_PRELUDE_CACHE` convention).
pub fn parse_flag(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && trimmed != "0"
}

/// Apply the GC knobs to a freshly created runtime.
///
/// The threshold is ALWAYS set (env override, else [`DEFAULT_GC_THRESHOLD`])
/// because QuickJS's 256 KiB shell default makes the collector fire
/// mid-parse on browser worlds. The memory limit is only touched when
/// `KYVELIX_GC_MEM_LIMIT` is set, so the per-runtime option (or the engine
/// path's mapping of `None`) otherwise stands.
pub(crate) fn apply_to_runtime(rt: &Runtime) {
    let raw = rt.raw_rt();
    if let Some(limit) = memory_limit() {
        // SAFETY: `raw` is the live runtime behind `rt`.
        unsafe { ffi::JS_SetMemoryLimit(raw, limit) };
    }
    // SAFETY: `raw` is the live runtime behind `rt`.
    unsafe { JS_SetGCThreshold(raw, effective_gc_threshold()) };
}

/// Current GC threshold in bytes (`JS_GetGCThreshold`): the heap-growth
/// distance between automatic collections.
pub(crate) fn threshold_of(rt: *mut ffi::JSRuntime) -> usize {
    // SAFETY: `rt` is a live runtime pointer supplied by `Runtime`.
    unsafe { JS_GetGCThreshold(rt) }
}

/// GC threshold used while a prelude is being installed into a world.
///
/// KYVELIX-W72A: mid-install collections are pure overhead — the shim
/// prelude's live set only grows during install, so each threshold-triggered
/// pass marks a growing heap and frees almost nothing. Measured on the real
/// 2.5 MB dom prelude: at the 1 MiB default the install's execute pass costs
/// ~16.3 ms; at 64 MiB ~12.2 ms (~4 ms of GC passes removed per world).
/// 64 MiB bounds the worst-case uncollected install churn while removing
/// those passes; the threshold is restored when the guard drops, so page
/// execution afterwards keeps the normal (env-overridable) threshold.
pub(crate) const INSTALL_GC_THRESHOLD: usize = 64 * 1024 * 1024;

/// RAII guard that raises a runtime's GC threshold for prelude installation
/// and restores the previous value on drop (panic-safe).
pub(crate) struct InstallGcGuard {
    rt: *mut ffi::JSRuntime,
    prev: usize,
}

/// Raise `rt`'s GC threshold to at least [`INSTALL_GC_THRESHOLD`] for the
/// duration of a prelude install. Returns the guard restoring the previous
/// threshold on drop.
pub(crate) fn raise_for_install(rt: *mut ffi::JSRuntime) -> InstallGcGuard {
    // SAFETY: `rt` is a live runtime pointer supplied by `Runtime`/`Context`.
    let prev = unsafe { JS_GetGCThreshold(rt) };
    if prev < INSTALL_GC_THRESHOLD {
        // SAFETY: `rt` is live.
        unsafe { JS_SetGCThreshold(rt, INSTALL_GC_THRESHOLD) };
    }
    InstallGcGuard { rt, prev }
}

impl Drop for InstallGcGuard {
    fn drop(&mut self) {
        // SAFETY: `rt` is still live (the guard is held only across calls on
        // the owning runtime) and the previous threshold is restored exactly.
        unsafe { JS_SetGCThreshold(self.rt, self.prev) };
    }
}

/// Read an env var as a lossy string (Linux paths/values are UTF-8 in
/// practice; a non-UTF-8 value is treated as unset).
fn env_value(name: &str) -> Option<String> {
    std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_bytes_accepts_decimal_and_zero() {
        assert_eq!(parse_bytes("1048576"), Some(1024 * 1024));
        assert_eq!(parse_bytes(" 4096 "), Some(4096));
        assert_eq!(parse_bytes("0"), Some(0));
    }

    #[test]
    fn parse_bytes_rejects_junk() {
        assert_eq!(parse_bytes(""), None);
        assert_eq!(parse_bytes("   "), None);
        assert_eq!(parse_bytes("4MiB"), None);
        assert_eq!(parse_bytes("-1"), None);
    }

    #[test]
    fn parse_flag_zero_and_empty_disable() {
        assert!(!parse_flag("0"));
        assert!(!parse_flag(""));
        assert!(parse_flag("1"));
        assert!(parse_flag("true"));
    }

    #[test]
    fn knobs_are_inert_without_env() {
        // No KYVELIX_GC_* set in the test environment: the memory limit and
        // the threshold override stay unset, and teardown GC is on by
        // default.
        assert_eq!(memory_limit(), None);
        assert_eq!(gc_threshold(), None);
        assert!(run_gc_on_drop(), "teardown GC is on by default");
        assert_eq!(effective_gc_threshold(), DEFAULT_GC_THRESHOLD);
    }

    #[test]
    fn default_gc_threshold_is_applied_to_runtimes() {
        // KYVELIX-W64-GC: fresh runtimes get DEFAULT_GC_THRESHOLD (1 MiB),
        // NOT QuickJS's 256 KiB shell default — the collector must not fire
        // mid-parse on a multi-MiB browser world.
        let rt = Runtime::new().expect("runtime");
        assert_eq!(rt.gc_threshold(), DEFAULT_GC_THRESHOLD);
        drop(rt);
    }

    #[test]
    fn threshold_env_is_read_and_zero_is_ignored() {
        std::env::set_var("KYVELIX_GC_THRESHOLD", "0");
        assert_eq!(gc_threshold(), None, "0 would GC on every allocation");
        std::env::set_var("KYVELIX_GC_THRESHOLD", "2097152");
        assert_eq!(gc_threshold(), Some(2 * 1024 * 1024));
        std::env::remove_var("KYVELIX_GC_THRESHOLD");
        assert_eq!(gc_threshold(), None);
    }

    #[test]
    fn runtime_knobs_reach_the_engine() {
        let baseline = Runtime::new().expect("runtime");
        assert_eq!(
            baseline.gc_threshold(),
            DEFAULT_GC_THRESHOLD,
            "engine default GC threshold"
        );
        drop(baseline);

        std::env::set_var("KYVELIX_GC_THRESHOLD", "4194304");
        std::env::set_var("KYVELIX_GC_MEM_LIMIT", "16777216");
        let rt = Runtime::new().expect("runtime");
        assert_eq!(rt.gc_threshold(), 4 * 1024 * 1024);
        let mut usage = ffi::JSMemoryUsage::default();
        // SAFETY: `rt` is live and `usage` is a valid out-pointer.
        unsafe { ffi::JS_ComputeMemoryUsage(rt.raw_rt(), &mut usage) };
        assert_eq!(usage.malloc_limit, 16 * 1024 * 1024);
        drop(rt);

        std::env::remove_var("KYVELIX_GC_THRESHOLD");
        std::env::remove_var("KYVELIX_GC_MEM_LIMIT");
        let after = Runtime::new().expect("runtime");
        assert_eq!(after.gc_threshold(), DEFAULT_GC_THRESHOLD);
    }

    /// QuickJS heap bytes currently allocated on `rt` (`malloc_size`).
    fn heap_bytes(rt: &Runtime) -> i64 {
        let mut usage = ffi::JSMemoryUsage::default();
        // SAFETY: `rt` is live and `usage` is a valid out-pointer.
        unsafe { ffi::JS_ComputeMemoryUsage(rt.raw_rt(), &mut usage) };
        usage.malloc_size
    }

    /// A large structure that is ONLY collectable by the cycle collector:
    /// a 150k-object ring reachable solely from the context's global
    /// object. `JS_FreeContext` drops the global's references, but every
    /// ring node keeps its predecessor's refcount at 1, so nothing is
    /// freed until `JS_RunGC` runs.
    const CYCLIC_GARBAGE: &str = r#"
        (function () {
            const first = { tag: 0 };
            let prev = first;
            for (let i = 1; i < 150000; i++) {
                const node = { tag: i, back: prev };
                prev.next = node;
                prev = node;
            }
            prev.next = first; // close the ring: pure reference cycle
            globalThis.__ring = first;
            return 150000;
        })()
    "#;

    #[test]
    fn gc_on_drop_reclaims_cyclic_garbage() {
        // KYVELIX-W64-GC (round-2 memory agent, item 4): the default-on
        // teardown pass must actually run. Allocate a big reference cycle
        // in a context on a LONG-LIVED runtime (so `JS_FreeRuntime`'s own
        // `JS_RunGC` cannot be what reclaims it), drop the context, and
        // assert the runtime heap falls back to (almost) its baseline.
        //
        // NB: this asserts the DEFAULT behaviour. Running the suite with
        // KYVELIX_GC_ON_DROP=0 in the environment fails it by design.
        assert!(run_gc_on_drop(), "gc-on-drop must be on by default");

        let rt = Runtime::new().expect("runtime");
        let baseline = heap_bytes(&rt);

        let allocated = {
            let mut ctx = rt.new_context().expect("context");
            let out = ctx
                .eval_value(CYCLIC_GARBAGE, "cycle.js")
                .expect("cyclic garbage eval");
            assert_eq!(out.to_display_string(), "150000");
            drop(out);
            // KYVELIX-W69-FIX: the teardown GC now runs BEFORE JS_FreeContext
            // (post-free JS_RunGC crashes on GC-tracked objects), so the ring
            // must be unreachable at that point — clear the global first.
            let cleared = ctx
                .eval_value("globalThis.__ring = null; 'ok'", "clear.js")
                .expect("clear eval");
            assert_eq!(cleared.to_display_string(), "ok");
            drop(cleared);
            let live = heap_bytes(&rt);
            assert!(
                live > baseline + 4 * 1024 * 1024,
                "test premise: the ring must be big enough to see (baseline {baseline} B, live {live} B)"
            );
            live
        }; // <- Context::drop: JS_FreeContext + (default-on) JS_RunGC

        let after = heap_bytes(&rt);
        // Slack for what a collection legitimately keeps: interned atoms
        // (runtime-wide, freed only at runtime teardown) and the compiled
        // function's bytecode if it is still referenced by the job list.
        let slack = 1024 * 1024;
        assert!(
            after <= baseline + slack,
            "gc-on-drop must reclaim the cycle: before={allocated} B, after={after} B, baseline={baseline} B"
        );
        eprintln!(
            "gc_on_drop: heap {baseline} -> {allocated} (ring live) -> {after} B after context drop"
        );

        // The runtime itself must still be healthy afterwards.
        let mut probe = rt.new_context().expect("context after gc");
        let out = probe
            .eval_value("1 + 1", "probe.js")
            .expect("post-gc eval");
        assert_eq!(out.to_display_string(), "2");
    }
}
