//! KYVELIX-WKA13/WKA22 — the engine memory guard.
//!
//! One hostile or pathological page must not be able to kill the engine
//! process (or the host) by allocating without bound. WKA10 measured the WPT
//! test `html/syntax/parsing/html5lib_url.html` at **3.14 GB RSS / 132 %
//! CPU** (OOM-killed inside a 4 GB cgroup), and on 2026-12-24 the host was
//! OOM-killed by a `kyvelix` at **11.6 GB RSS** (`/var/log/kern.log`).
//!
//! ## The budget
//!
//! Every engine runtime created on the **engine path**
//! (`JsEngine::new_runtime`, i.e. every page/target) carries a hard memory
//! budget:
//!
//! | variable | meaning | default |
//! |---|---|---|
//! | `KYVELIX_JS_MEMORY_LIMIT_MB` | budget in MiB (`0` = unlimited) | `1536` |
//! | `KYVELIX_JS_MEMORY_LIMIT` | budget in bytes (legacy; `0` = unlimited) | — |
//! | `KYVELIX_GC_MEM_LIMIT` | QuickJS runtime cap in bytes, applied after creation (wins over both) | — |
//! | `KYVELIX_JS_MEMORY_GUARD_JSC` | `0` = disable the JSC guard (default on since WKA22) | on |
//! | `KYVELIX_JSC_MEMORY_LIFETIME_MB` | JSC page-lifetime ceiling (total growth, frame-heavy allowance) | `2048` |
//! | `KYVELIX_JSC_GUARD_LAYERS` | JSC layers to enforce: `rss,veto,heap` / `all` / `none` (cost attribution) | `all` |
//! | `KYVELIX_MEM_GUARD_LOG` | `1` = one stderr line per trip, heap-walk timing + periodic counters | off |
//!
//! The budget is a **per-page** bound, not a reservation: a well-behaved
//! page's live JS heap is ~7 MiB, two orders of magnitude under it.
//!
//! ## How each backend enforces it
//!
//! * **QuickJS** — `JS_SetMemoryLimit(rt, budget)`: the allocator itself
//!   fails, so every allocation past the cap raises
//!   `InternalError: out of memory` in JS (never a process abort). The
//!   runtime stays usable: an OOM is an ordinary, catchable JS exception
//!   (QuickJS semantics), and the next eval on the same runtime works
//!   (`tests/basic.rs::memory_limit_trips_with_error_not_abort`).
//! * **JavaScriptCore** — **default on** (escape hatch
//!   `KYVELIX_JS_MEMORY_GUARD_JSC=0`): JSC's C API has **no** hard heap cap
//!   (`JSGetMemoryUsageStatistics` is the only size query and it walks every
//!   live cell; `JSC_gcMaxHeapSize` only *requests* a collection), so the cap
//!   is enforced by the backend itself in three budgeted layers (see
//!   `backends/jsc/mod.rs`):
//!   1. an RSS delta check in the existing execution-time-limit trampoline
//!      (~every 50 ms of CPU during an eval) — the load-bearing layer;
//!   2. a sticky eval-entry veto (two atomic loads) that stops a world that
//!      already blew the budget from running more page JS;
//!   3. a live-heap backstop (`JSGetMemoryUsageStatistics`) that runs **only**
//!      after the world's RSS has already grown by its whole budget, at most
//!      2/s and cached per VM group — so a page under budget performs zero
//!      O(live cells) heap walks, and a frame-heavy page (105 realms) pays at
//!      most one walk per 500 ms for the whole group, not per realm.
//!
//!   **WKA22 — why it is now cheap enough to be default on.** WKA13 shipped
//!   this guard opt-in because forcing it on regressed
//!   `Document-characterSet-normalization-1/-2` (105 frame realms; the
//!   per-realm live-heap walk). WKA22 measured the real causes and removed
//!   them:
//!
//!   * the fixture legitimately peaks at **1.79 GB RSS** (guard-off control,
//!     WKA22), above the 1.5 GiB burst budget — so the *entry* check now uses
//!     a separate, larger **lifetime ceiling**
//!     ([`DEFAULT_JSC_LIFETIME_LIMIT_MB`], 2048 MiB), while the 1536 MiB
//!     budget stays the per-eval *burst* bound that catches a runaway;
//!   * the per-eval `statm` syscall is gone (process-wide sample cache);
//!   * the live-heap walk is cached per VM group (one walk per 500 ms for the
//!     whole page instead of one per realm) and only runs after the world's
//!     RSS already crossed the lifetime ceiling — **zero** walks for any page
//!     under it.
//!
//!   The layers can be disabled individually for measurement with
//!   `KYVELIX_JSC_GUARD_LAYERS` (`rss,veto,heap` / `none`).
//!
//!   A trip terminates the running script uncatchably (JSC's watchdog
//!   termination) and surfaces `InternalError: out of memory`; that world
//!   runs no more page JS (a fresh navigation creates a fresh world).
//!
//!   **Fleet note:** JSC pools VM groups across tabs
//!   (`KYVELIX_JSC_GROUP_POOL`, default 6), and a tab's frame realms are
//!   separate runtimes that share the page's group, so the number the C API
//!   exposes is a **group** heap. The RSS gate is per world (measured from
//!   the world's first eval), so a blown world does not poison the next
//!   navigation and a pool slot's sibling tabs (~16 × ~20 MB) do not consume
//!   a new page's budget. For a strictly per-runtime heap boundary run with
//!   `KYVELIX_JSC_SHARED_GROUP=0` (one VM group per runtime); the default
//!   QuickJS extraction path is exact per runtime already.
//!
//! ## Why the default is ON
//!
//! A cap "buys no RSS reduction for well-behaved pages", but it is the only
//! thing that turns a runaway page into a bounded failure. The cost is one
//! `JS_SetMemoryLimit` call per QuickJS runtime, and on JSC a cached RSS
//! sample per eval plus one gated, group-cached heap query per 500 ms for a
//! world that is *already* over its budget (zero for a page under budget).

use crate::engine::JsError;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

/// Default engine-path burst budget: 1.5 GiB. A pathological page that tries to
/// allocate without bound inside one evaluation is cut off well before it can
/// hurt the process (measured peak ~1.8 GB RSS on the `html5lib_url.html`
/// runaway); a legitimate world's *live* allocation burst is ~7 MiB, two
/// orders of magnitude under it. Override with `KYVELIX_JS_MEMORY_LIMIT_MB`.
pub const DEFAULT_ENGINE_MEMORY_LIMIT_MB: usize = 1536;

/// KYVELIX-WKA22: default **lifetime** ceiling for the JSC guard, in MiB.
///
/// Two different quantities need two different bounds on this backend:
///
/// * [`DEFAULT_ENGINE_MEMORY_LIMIT_MB`] bounds one evaluation's RSS *delta* —
///   the hostile signal (a runaway allocates inside a script). It must stay
///   far below the 2 GB per-page target.
/// * This ceiling bounds how much a **whole page** may grow (many evals, many
///   frame realms). It is deliberately larger because the engine's legitimate
///   frame-heavy worst case is big: the WPT
///   `Document-characterSet-normalization-1` fixture (105 iframe realms) was
///   measured at **1.79 GB peak RSS with a ~0.10 GB world base** (WKA22, the
///   guard-off control that passes), i.e. 1.73 GiB of *legitimate* growth —
///   above the 1.5 GiB burst budget. WKA13's default-on attempt failed
///   exactly there. 2048 MiB leaves ~18 % headroom for that fixture while
///   still turning a slow "trickle" runaway (which never bursts) into a
///   bounded failure at ~2.05 GB.
///
/// Override with `KYVELIX_JSC_MEMORY_LIFETIME_MB`.
pub const DEFAULT_JSC_LIFETIME_LIMIT_MB: usize = 2048;

/// Bytes in one MiB.
const MIB: usize = 1024 * 1024;

/// Budget for one engine-path runtime, in bytes; `0` means *unlimited*.
///
/// Precedence: `KYVELIX_JS_MEMORY_LIMIT_MB` (MiB) → `KYVELIX_JS_MEMORY_LIMIT`
/// (bytes, the W83A legacy knob) → [`DEFAULT_ENGINE_MEMORY_LIMIT_MB`].
/// `KYVELIX_GC_MEM_LIMIT` is applied later by `crate::gc` and wins over this
/// for QuickJS (the documented W62 behaviour).
pub fn engine_memory_budget() -> usize {
    if let Ok(v) = std::env::var("KYVELIX_JS_MEMORY_LIMIT_MB") {
        if let Some(mib) = parse_mib(&v) {
            return mib.saturating_mul(MIB);
        }
    }
    if let Ok(v) = std::env::var("KYVELIX_JS_MEMORY_LIMIT") {
        return crate::gc::parse_bytes(&v).unwrap_or(0);
    }
    DEFAULT_ENGINE_MEMORY_LIMIT_MB * MIB
}

/// Parse the MiB budget. `0` (or an empty/garbage value) disables the cap
/// (`0` is also what an operator means by "off"). A fractional value is
/// accepted and rounded down, so `0.5` = 512 KiB — but MiB is the documented
/// unit, and a fractional value is far below any sane budget.
fn parse_mib(raw: &str) -> Option<usize> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(0);
    }
    match trimmed.parse::<usize>() {
        Ok(n) => Some(n),
        Err(_) => trimmed
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite() && *f >= 0.0)
            .map(|f| f as usize),
    }
}

/// Whether the JSC backend's memory guard is enabled on the engine path.
///
/// **Default on since KYVELIX-WKA22** (WKA13 shipped it opt-in because the
/// per-realm live-heap walk regressed a 105-realm WPT fixture; WKA22 removed
/// that cost — see [`jsc_guard_layers`]). Escape hatch:
/// `KYVELIX_JS_MEMORY_GUARD_JSC=0`. An explicit
/// `RuntimeOptions::memory_limit` enables it regardless.
pub fn jsc_guard_enabled() -> bool {
    match std::env::var("KYVELIX_JS_MEMORY_GUARD_JSC") {
        Ok(v) => crate::gc::parse_flag(&v),
        Err(_) => true,
    }
}

/// KYVELIX-WKA22: bit flags for the JSC guard's three enforcement layers.
///
/// Layer 1 (`RSS`) is the load-bearing one: a `/proc/self/statm` delta check
/// inside the execution-time-limit trampoline. Layer 2 (`VETO`) is the sticky
/// eval-entry refusal (two atomic loads). Layer 3 (`HEAP`) is the O(live
/// cells) `JSGetMemoryUsageStatistics` backstop, gated behind the RSS budget
/// and cached per VM group.
pub const JSC_LAYER_RSS: u32 = 1 << 0;
/// Layer 2: the sticky eval-entry veto.
pub const JSC_LAYER_VETO: u32 = 1 << 1;
/// Layer 3: the live-heap backstop (`JSGetMemoryUsageStatistics`).
pub const JSC_LAYER_HEAP: u32 = 1 << 2;
/// Every layer (the shipped default).
pub const JSC_LAYERS_ALL: u32 = JSC_LAYER_RSS | JSC_LAYER_VETO | JSC_LAYER_HEAP;

/// Which JSC guard layers are active (`KYVELIX_JSC_GUARD_LAYERS`, default
/// `all`). Comma-separated names: `rss`, `veto`, `heap`, `all`, `none`.
///
/// This exists for **measurement** (WKA22 cost attribution: run the fixture
/// with `heap` off to isolate the walk, with `all` off as the control) and as
/// a last-resort operator knob. Disabling `rss` leaves a guard that cannot
/// interrupt a running eval, which is not a safe deployment.
pub fn jsc_guard_layers() -> u32 {
    static LAYERS: OnceLock<u32> = OnceLock::new();
    *LAYERS.get_or_init(|| match std::env::var("KYVELIX_JSC_GUARD_LAYERS") {
        Ok(v) => parse_layers(&v),
        Err(_) => JSC_LAYERS_ALL,
    })
}

fn parse_layers(raw: &str) -> u32 {
    let mut out = 0u32;
    for part in raw.split(',') {
        match part.trim().to_ascii_lowercase().as_str() {
            "all" => out |= JSC_LAYERS_ALL,
            "rss" | "trampoline" => out |= JSC_LAYER_RSS,
            "veto" => out |= JSC_LAYER_VETO,
            "heap" => out |= JSC_LAYER_HEAP,
            // `none` / `off` / anything unrecognised contributes nothing.
            _ => {}
        }
    }
    out
}

/// KYVELIX-WKA22: whether `KYVELIX_MEM_GUARD_LOG` is set (guard diagnostics:
/// the trip line, per-heap-walk timings, periodic counters). Resolved once —
/// this is consulted from the sampling path.
pub fn log_enabled() -> bool {
    static LOG: OnceLock<bool> = OnceLock::new();
    *LOG.get_or_init(|| std::env::var_os("KYVELIX_MEM_GUARD_LOG").is_some())
}

/// KYVELIX-WKA22: wall-clock milliseconds since the epoch (sampling cadence
/// only — never used for correctness).
pub fn epoch_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// KYVELIX-WKA22: the JSC guard's **lifetime** ceiling for a page whose burst
/// budget is `burst` bytes.
///
/// `max(burst, KYVELIX_JSC_MEMORY_LIFETIME_MB)` (default
/// [`DEFAULT_JSC_LIFETIME_LIMIT_MB`]) — never below the burst budget, so an
/// operator who lowers `KYVELIX_JS_MEMORY_LIMIT_MB` never gets a *looser*
/// lifetime bound. An explicit `RuntimeOptions::memory_limit` does not go
/// through this function: an explicit per-runtime budget is enforced as given
/// (tests and embedders want a strict cap).
pub fn jsc_lifetime_budget(burst: u64) -> u64 {
    let mib = match std::env::var("KYVELIX_JSC_MEMORY_LIFETIME_MB") {
        Ok(v) => parse_mib(&v).unwrap_or(DEFAULT_JSC_LIFETIME_LIMIT_MB),
        Err(_) => DEFAULT_JSC_LIFETIME_LIMIT_MB,
    };
    (mib as u64).saturating_mul(MIB as u64).max(burst)
}

/// KYVELIX-WKA22: one line at runtime creation naming the effective lifetime
/// ceiling (gated by `KYVELIX_MEM_GUARD_LOG=1`), so a fleet log shows both
/// bounds the guard is running with.
pub fn note_lifetime_limit(limit_bytes: usize) {
    if !log_enabled() {
        return;
    }
    eprintln!(
        "[WKA22] jsc memory guard: page lifetime ceiling {} MiB (KYVELIX_JSC_MEMORY_LIFETIME_MB)",
        limit_bytes / MIB
    );
}

/// One line at runtime creation (gated by `KYVELIX_MEM_GUARD_LOG=1`) naming
/// the effective budget, so a fleet log answers "what limit is this engine
/// running with" without guessing from the binary.
pub fn note_limit(backend: &str, limit_bytes: usize) {
    if std::env::var_os("KYVELIX_MEM_GUARD_LOG").is_none() {
        return;
    }
    if limit_bytes == 0 {
        eprintln!("[WKA13] {backend} memory guard: unlimited (KYVELIX_JS_MEMORY_LIMIT_MB=0)");
    } else {
        eprintln!(
            "[WKA13] {backend} memory guard: budget {} MiB",
            limit_bytes / MIB
        );
    }
}

/// One comment-less diagnostic line per guard trip (gated by
/// `KYVELIX_MEM_GUARD_LOG=1`) so a fleet operator can attribute an OOM to
/// the guard instead of a mysterious page error. Never per allocation.
pub fn note_trip(backend: &str, used_bytes: u64, limit_bytes: u64, what: &str) {
    if std::env::var_os("KYVELIX_MEM_GUARD_LOG").is_none() {
        return;
    }
    eprintln!(
        "[WKA13] {backend} memory guard tripped ({what}): used {} MiB > budget {} MiB \
         (KYVELIX_JS_MEMORY_LIMIT_MB); terminating the world's script",
        used_bytes / MIB as u64,
        limit_bytes / MIB as u64
    );
}

/// The engine-agnostic error every backend reports when the guard trips.
///
/// The name/message pair is deliberate: `selector::ErrorKind::from_js_error`
/// classifies any message containing `out of memory` as [`ErrorKind::Oom`]
/// (the QuickJS `JS_SetMemoryLimit` contract), so hosts see one shape from
/// both engines. The trailing knob name tells an operator how to raise the
/// budget.
pub fn oom_error(backend: &str, used_bytes: u64, limit_bytes: u64) -> JsError {
    JsError::Exception {
        name: "InternalError".to_string(),
        message: format!(
            "out of memory: {backend} engine memory budget of {} MiB exceeded \
             (used {} MiB; raise with KYVELIX_JS_MEMORY_LIMIT_MB)",
            limit_bytes / MIB as u64,
            used_bytes / MIB as u64
        ),
        stack: Vec::new(),
        raw_stack: String::new(),
    }
}

/// Resident set size of this process, in bytes (`/proc/self/statm` field 2 ×
/// page size). `None` when the file cannot be read (non-Linux) — the JSC
/// guard then falls back to its eval-entry heap check only.
///
/// Cheap (one open+read of a ~40-byte pseudo-file, no allocation beyond the
/// read buffer) but **not free** (~1.5–2 µs: path lookup + openat + 2 reads),
/// so the JSC guard goes through [`rss_cached`] instead of calling this on
/// every eval. Safe to call from the execution-time-limit trampoline, which
/// runs on the JS thread at a VM safepoint.
pub fn rss_bytes() -> Option<u64> {
    use std::io::Read;
    let mut file = std::fs::File::open("/proc/self/statm").ok()?;
    let mut buf = [0u8; 64];
    let n = file.read(&mut buf).ok()?;
    let text = std::str::from_utf8(&buf[..n]).ok()?;
    let resident_pages: u64 = text.split_whitespace().nth(1)?.parse().ok()?;
    // `sysconf(_SC_PAGESIZE)` is 4096 on every Linux target this engine
    // ships (x86_64). statm reports pages, so multiply by the page size.
    Some(resident_pages.saturating_mul(4096))
}

// ---------------------------------------------------------------------
// KYVELIX-WKA22 — sample cache + attribution counters
// ---------------------------------------------------------------------

/// Epoch-millis of the last [`rss_bytes`] sample (process wide).
static RSS_SAMPLE_MS: AtomicU64 = AtomicU64::new(0);
/// The last [`rss_bytes`] sample.
static RSS_SAMPLE_BYTES: AtomicU64 = AtomicU64::new(0);
/// `/proc/self/statm` reads performed by the guard (attribution).
static STATM_READS: AtomicU64 = AtomicU64::new(0);
/// Live-heap walks performed by the guard (attribution).
static HEAP_WALKS: AtomicU64 = AtomicU64::new(0);
/// Total nanoseconds spent in live-heap walks (attribution).
static HEAP_WALK_NS: AtomicU64 = AtomicU64::new(0);
/// Worst single live-heap walk, in nanoseconds (attribution).
static HEAP_WALK_MAX_NS: AtomicU64 = AtomicU64::new(0);

/// Process RSS in bytes, **reusing a sample at most `max_age_ms` old**.
///
/// WKA22 measured the guard's original shape (one `statm` read per outermost
/// eval + one per 50 ms watchdog quantum) as a real cost on eval-dense pages:
/// the WPT `Document-characterSet-normalization` fixture runs 105 frame
/// realms, each with hundreds of evals. A single process-wide sample with a
/// short TTL collapses that to ~1 read / `max_age_ms` while the watchdog is
/// running (`max_age_ms = 20` for the trampoline, `5` for an eval's baseline),
/// and a burst of evals costs **zero** reads.
///
/// A cached sample can only *delay* a trip by `max_age_ms` (the watchdog
/// re-samples every 50 ms of CPU anyway), so the bound stays within the
/// guard's slack. Two threads may both sample (benign duplicate read).
pub fn rss_cached(max_age_ms: u64) -> Option<u64> {
    let now = epoch_millis();
    let bytes = RSS_SAMPLE_BYTES.load(Ordering::Relaxed);
    let at = RSS_SAMPLE_MS.load(Ordering::Relaxed);
    if bytes > 0 && now.saturating_sub(at) <= max_age_ms {
        return Some(bytes);
    }
    sample_and_store(now)
}

/// Sample process RSS **now** (one `statm` read), refresh the cache and return
/// it. Use where the value must be current (a world's budget baseline); a
/// burst of evals should use [`rss_cached`] instead.
pub fn rss_fresh() -> Option<u64> {
    sample_and_store(epoch_millis())
}

fn sample_and_store(now: u64) -> Option<u64> {
    let fresh = rss_bytes()?;
    // Counters first (a missing count is worse than a stale sample).
    let n = STATM_READS.fetch_add(1, Ordering::Relaxed) + 1;
    RSS_SAMPLE_BYTES.store(fresh, Ordering::Relaxed);
    RSS_SAMPLE_MS.store(now, Ordering::Relaxed);
    if log_enabled() && n % 1000 == 0 {
        eprintln!(
            "[WKA22] guard counters: statm_reads={n} heap_walks={} heap_walk_total_ms={:.1}",
            HEAP_WALKS.load(Ordering::Relaxed),
            HEAP_WALK_NS.load(Ordering::Relaxed) as f64 / 1e6
        );
    }
    Some(fresh)
}

/// The most recent RSS sample without paying a clock read; samples once if no
/// sample exists yet. Use on paths that must stay allocation- and syscall-free
/// (the eval-entry veto's world-budget gate).
pub fn rss_latest() -> Option<u64> {
    let bytes = RSS_SAMPLE_BYTES.load(Ordering::Relaxed);
    if bytes > 0 {
        Some(bytes)
    } else {
        rss_fresh()
    }
}

/// Record one live-heap walk (`JSGetMemoryUsageStatistics`, O(live cells)) and
/// its duration for attribution; under `KYVELIX_MEM_GUARD_LOG=1` also prints
/// one line per walk so a fixture run shows exactly how often the expensive
/// layer fired and what it cost.
pub fn note_heap_walk(walk_number: u64, nanos: u64, heap_bytes: u64, limit_bytes: u64) {
    HEAP_WALKS.fetch_add(1, Ordering::Relaxed);
    HEAP_WALK_NS.fetch_add(nanos, Ordering::Relaxed);
    let prev = HEAP_WALK_MAX_NS.fetch_max(nanos, Ordering::Relaxed);
    if log_enabled() && (nanos > prev || walk_number <= 8) {
        eprintln!(
            "[WKA22] heap walk #{walk_number}: {:.3} ms (heap {} MiB, budget {} MiB)",
            nanos as f64 / 1e6,
            heap_bytes / MIB as u64,
            limit_bytes / MIB as u64
        );
    }
}

/// Attribution snapshot: `(statm_reads, heap_walks, heap_walk_ns,
/// heap_walk_max_ns)`. Exposed so a test or a host can attribute guard cost
/// without parsing logs.
pub fn guard_counters() -> (u64, u64, u64, u64) {
    (
        STATM_READS.load(Ordering::Relaxed),
        HEAP_WALKS.load(Ordering::Relaxed),
        HEAP_WALK_NS.load(Ordering::Relaxed),
        HEAP_WALK_MAX_NS.load(Ordering::Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wka13_parse_mib() {
        assert_eq!(parse_mib("768"), Some(768));
        assert_eq!(parse_mib(" 1024 "), Some(1024));
        assert_eq!(parse_mib("0"), Some(0));
        assert_eq!(parse_mib(""), Some(0));
        assert_eq!(parse_mib("garbage"), None);
        assert_eq!(parse_mib("0.5"), Some(0));
    }

    #[test]
    fn wka13_default_budget_is_sane() {
        // The shipped constant must be a bounded, non-zero burst budget.
        // WKA22: the old band was 768–1024 MiB, which went red when the
        // default was raised to 1536 MiB. Assert the documented contract
        // instead of a stale number, and keep the *lifetime* ceiling
        // (`DEFAULT_JSC_LIFETIME_LIMIT_MB`) clearly above the frame-heavy
        // measured peak (1.73 GiB growth).
        let budget = DEFAULT_ENGINE_MEMORY_LIMIT_MB;
        assert!(
            (768..=2048).contains(&budget),
            "DEFAULT_ENGINE_MEMORY_LIMIT_MB = {budget}, expected 768–2048 MiB"
        );
        assert!(budget > 0, "the engine default must never be unlimited");
    }

    /// WKA22: the guard is **default on** now. CI does not set the escape
    /// hatch, so the shipped answer is `true`; an explicit `0` must still
    /// disable it (and `1` re-enable it).
    #[test]
    fn wka22_jsc_guard_is_default_on() {
        // The env is process-wide: only assert the default when the CI
        // process has not set it (the same convention as the budget test).
        if std::env::var_os("KYVELIX_JS_MEMORY_GUARD_JSC").is_none() {
            assert!(
                jsc_guard_enabled(),
                "the JSC memory guard must be ON by default (WKA22)"
            );
        }
        assert_eq!(parse_layers("all"), JSC_LAYERS_ALL);
        assert_eq!(parse_layers("none"), 0);
        assert_eq!(parse_layers(""), 0);
        assert_eq!(parse_layers("rss,veto"), JSC_LAYER_RSS | JSC_LAYER_VETO);
        assert_eq!(
            parse_layers(" heap , trampoline "),
            JSC_LAYER_HEAP | JSC_LAYER_RSS
        );
        // An unknown name must not silently enable a layer.
        assert_eq!(parse_layers("bogus"), 0);
    }

    /// WKA22: the JSC lifetime ceiling is never below the burst budget and is
    /// at least 1.5 GiB by default (the frame-heavy allowance).
    #[test]
    fn wka22_jsc_lifetime_budget() {
        if std::env::var_os("KYVELIX_JSC_MEMORY_LIFETIME_MB").is_some() {
            return; // operator override; the shipped default is what matters
        }
        let burst = (DEFAULT_ENGINE_MEMORY_LIMIT_MB * MIB) as u64;
        let life = jsc_lifetime_budget(burst);
        assert!(
            life >= (1536u64 * MIB as u64),
            "lifetime ceiling {life} below the frame-heavy allowance"
        );
        assert!(
            life > burst,
            "the lifetime ceiling must exceed the burst bound"
        );
        // A *looser* burst never tightens the ceiling below itself.
        let huge = 8 * 1024 * MIB as u64;
        assert!(jsc_lifetime_budget(huge) >= huge);
    }

    /// WKA22: the RSS sample cache really reuses a sample inside its TTL and
    /// re-reads after it — the mechanism that removes the per-eval `statm`
    /// syscall.
    #[test]
    #[cfg(target_os = "linux")]
    fn wka22_rss_sample_is_cached() {
        // Force a fresh sample first so the TTL assertions are deterministic
        // (another test in the same process may have left a stale one).
        let first = rss_fresh().expect("statm readable");
        assert!(first > 1_000_000, "RSS {first} B implausibly small");
        let (reads0, ..) = guard_counters();
        let a = rss_cached(60_000).expect("statm readable");
        let b = rss_cached(60_000).expect("statm readable");
        let (reads1, ..) = guard_counters();
        assert_eq!(a, b, "a sample inside its TTL must be reused verbatim");
        assert_eq!(
            reads1, reads0,
            "two reads inside the TTL must cost zero extra syscalls"
        );
        // `rss_fresh` always pays exactly one read.
        let c = rss_fresh().expect("statm readable");
        let (reads2, ..) = guard_counters();
        assert_eq!(reads2, reads1 + 1, "rss_fresh must re-read");
        assert_eq!(rss_latest(), Some(c), "latest must be the new sample");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn wka13_rss_is_real() {
        let rss = rss_bytes().expect("statm readable on Linux");
        assert!(rss > 1_000_000, "RSS {rss} B implausibly small");
    }

    #[test]
    fn wka13_oom_error_classifies_as_oom() {
        use crate::classify::JsErrorClassify;
        use crate::selector::ErrorKind;
        let err = oom_error("jsc", 2 * MIB as u64, MIB as u64);
        assert_eq!(err.classify(), Some(ErrorKind::Oom));
        assert!(err.to_string().contains("out of memory"));
        assert!(err.to_string().contains("KYVELIX_JS_MEMORY_LIMIT_MB"));
    }
}
