//! KYVELIX-WKA13 — the engine memory guard.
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
//! | `KYVELIX_JS_MEMORY_LIMIT_MB` | budget in MiB (`0` = unlimited) | `1024` |
//! | `KYVELIX_JS_MEMORY_LIMIT` | budget in bytes (legacy; `0` = unlimited) | — |
//! | `KYVELIX_GC_MEM_LIMIT` | QuickJS runtime cap in bytes, applied after creation (wins over both) | — |
//! | `KYVELIX_MEM_GUARD_LOG` | `1` = one stderr line per trip | off |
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
//! * **JavaScriptCore** — JSC's C API has **no** hard heap cap
//!   (`JSGetMemoryUsageStatistics` is the only size query and it walks every
//!   live cell; `JSC_gcMaxHeapSize` only *requests* a collection). The cap is
//!   therefore enforced by the backend itself, in two layers (see
//!   `backends/jsc/mod.rs`): a cheap RSS delta check in the existing
//!   execution-time-limit trampoline (which already runs every ~50 ms of CPU
//!   during an eval, tripping at 1.5× the budget because RSS is a superset
//!   of the JS heap), and a live-heap check at eval entry throttled to ~2/s
//!   that charges each world only for its *growth* over the group heap it
//!   inherited (the group is JSC's allocator boundary and carries a tab's
//!   frame realms; growth attribution keeps a fresh navigation from being
//!   billed for a still-resident blown world). A
//!   trip terminates the running script uncatchably (JSC's watchdog
//!   termination) and surfaces `InternalError: out of memory`; that world
//!   runs no more page JS (a fresh navigation creates a fresh world).
//!
//!   **Fleet note:** JSC pools VM groups across tabs
//!   (`KYVELIX_JSC_GROUP_POOL`, default 6), and a tab's frame realms are
//!   separate runtimes that share the page's group, so the number the C API
//!   exposes is a **group** heap. Each world is charged only for its growth
//!   over that group heap, so a pool slot's sibling tabs (~16 × ~20 MB) do
//!   not consume a new page's budget, and a blown world does not poison the
//!   next navigation. The RSS-delta window additionally bounds any single
//!   evaluation. For a strictly per-runtime heap boundary run with
//!   `KYVELIX_JSC_SHARED_GROUP=0` (one VM group per runtime); the default
//!   QuickJS extraction path is exact per runtime already.
//!
//! ## Why the default is ON
//!
//! A cap "buys no RSS reduction for well-behaved pages", but it is the only
//! thing that turns a runaway page into a bounded failure. The cost is one
//! `JS_SetMemoryLimit` call per QuickJS runtime, one `/proc/self/statm` read
//! per outermost eval for JSC, and one gated heap query per 500 ms on
//! single-page JSC runtimes.

use crate::engine::JsError;

/// Default engine-path budget: 1 GiB. A pathological page is cut off well
/// before it can hurt the process; a legitimate world is ~7 MiB, and the
/// heaviest WPT fixture that legitimately needs headroom (a ~105-iframe
/// `Document-characterSet-normalization` page, W184A) peaked around
/// ~1.06 GB RSS *including* the engine's Rust-side frames, under this cap's
/// JS-heap share. Override with `KYVELIX_JS_MEMORY_LIMIT_MB`.
pub const DEFAULT_ENGINE_MEMORY_LIMIT_MB: usize = 1024;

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
/// read buffer) and safe to call from the execution-time-limit trampoline,
/// which runs on the JS thread at a VM safepoint.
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
        // No env in the test process (CI does not set the knob): 1 GiB.
        // The value is in the documented 768–1024 MiB band.
        let budget = DEFAULT_ENGINE_MEMORY_LIMIT_MB * MIB;
        assert!((768 * MIB..=1024 * MIB).contains(&budget));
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
