//! KYVELIX-W404A — closed-tab heap reclamation + Rust-side teardown retention.
//!
//! Gated on the JSC backend: exercises the synchronous collection hook
//! (`JSSynchronousGarbageCollectForDebugging`, resolved at runtime by dlsym
//! with a fail-safe fallback to `JSGarbageCollect`) and verifies that 100
//! sequential open/close cycles keep RSS and JSC heap flat instead of
//! growing linearly with the closed-tab count.
#![cfg(feature = "backend-jsc")]

use jsrt::backends::jsc::{live_context_count, synchronous_gc_available, JscRuntime};
use jsrt::engine::JsContextHandle;

fn rss_kib() -> u64 {
    if let Ok(text) = std::fs::read_to_string("/proc/self/smaps_rollup") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Rss:") {
                if let Some(kb) = rest.trim().strip_suffix("kB") {
                    if let Ok(v) = kb.trim().parse::<u64>() {
                        return v;
                    }
                }
            }
        }
    }
    0
}

fn mb(kib: u64) -> f64 {
    kib as f64 / 1024.0
}

#[test]
fn w404a_100_open_close_cycles_rss_and_heap_plateau() {
    let available = synchronous_gc_available();
    eprintln!(
        "W404A sync-gc-symbol={} live_contexts_before={}",
        available,
        live_context_count()
    );
    if !available {
        // Fail-safe path: libraries without the exported debug hook keep
        // the legacy hint-only behaviour, so the plateau assertion below
        // does not apply. Verified on the linked 2.52.6 library in CI/report.
        return;
    }

    let rt = JscRuntime::new();
    let mut root = rt.new_context_concrete().expect("root context");
    // KYVELIX-W755A: `heap_stats()` used to be able to answer a struct full of
    // zeros (and the assertions below then compared 0 with 0 and passed
    // vacuously). Ask the instrument whether it can measure at all; if it
    // cannot, say so and skip the heap assertions instead of "passing".
    let base_stats = root.heap_stats();
    let instrument_ok = base_stats.as_ref().map(|s| s.available()).unwrap_or(false);
    eprintln!(
        "W404A heap-instrument available={} stats={:?}",
        instrument_ok, base_stats
    );
    let base_heap = base_stats.as_ref().and_then(|s| s.bytes_used()).unwrap_or(0);
    if instrument_ok {
        assert!(
            base_heap > 0,
            "heapSize must be a real byte count when available (got {base_heap})"
        );
    }
    let base_rss = rss_kib();
    assert_eq!(live_context_count(), 1, "only the root world is live");

    let mut rss_at_10 = 0u64;
    let mut rss_at_99 = 0u64;
    let mut heap_at_99 = 0u64;
    for cycle in 0..100 {
        let mut ctx = rt.new_context_concrete().expect("tab context");
        // Exercise the host-fn registry + pending length batch on every
        // world (the per-context Rust table that must be released on drop).
        for i in 0..8 {
            let name = format!("__w404a_host_{i}");
            ctx.register_fn(name.as_str(), 2, Box::new(move |_c, _a| Ok(serde_json::json!(i))))
                .expect("register host fn");
        }
        // Allocate a non-trivial closed-tab heap: 3,000 live objects kept
        // on the world global, plus transient churn.
        let result = ctx
            .eval(
                "(function(){let a=[];for(let i=0;i<3000;i++){a.push({i:i,s:'x'+i,nested:{v:i}});}\
                 globalThis.__w404a_keep=a;for(let j=0;j<6000;j++){({t:j});}\
                 return a.length;})()",
                "w404a-cycle.js",
            )
            .expect("eval");
        assert_eq!(result.to_display_string(), "3000");
        drop(result);
        drop(ctx);
        assert_eq!(
            live_context_count(),
            1,
            "closed world must unregister from CONTEXTS at cycle {cycle}"
        );
        if cycle == 10 {
            rss_at_10 = rss_kib();
        }
        if cycle == 99 {
            rss_at_99 = rss_kib();
            heap_at_99 = root.heap_stats().and_then(|s| s.bytes_used()).unwrap_or(0);
        }
    }

    // Explicit root collection must also collect synchronously (the same
    // hook backs JsContextHandle::gc), leaving only constant cache/VM cost.
    root.gc();
    let final_heap = root.heap_stats().and_then(|s| s.bytes_used()).unwrap_or(0);
    let final_rss = rss_kib();
    let growth_10_to_99 = mb(rss_at_99.saturating_sub(rss_at_10));
    let retained_heap = (heap_at_99 as f64 - base_heap as f64) / (1024.0 * 1024.0);
    let final_heap_mb = final_heap as f64 / (1024.0 * 1024.0);
    eprintln!(
        "W404A cycles=100 base_rss={:.2}MB rss@10={:.2}MB rss@99={:.2}MB rss_final={:.2}MB \
         heap@99_retained={:+.2}MB heap_final={:.2}MB",
        mb(base_rss),
        mb(rss_at_10),
        mb(rss_at_99),
        mb(final_rss),
        retained_heap,
        final_heap_mb
    );

    // Plateau, not monotonic growth: per-tab retention was ~5.7MB (113MB
    // over 20 cycles) before W404A; a flat curve stays within noise/bmalloc
    // variance across the last 90 cycles even though one generation's world
    // may remain conservatively rooted until the next teardown.
    assert!(
        growth_10_to_99 < 24.0,
        "RSS grew {growth_10_to_99:.2}MB from cycle 10 to 99 (expected plateau <24MB)"
    );
    // KYVELIX-W755A: the heap assertions are only meaningful with a live
    // instrument; a zero reading is reported as "unavailable" (see
    // JscHeapStats::available), never compared against another zero.
    if instrument_ok {
        assert!(
            heap_at_99 > 0 && final_heap > 0,
            "heap instrument reported {heap_at_99} / {final_heap} bytes after 100 cycles"
        );
        assert!(
            retained_heap < 24.0,
            "JSC heap retained after close {retained_heap:+.2}MB (expected one-generation plateau <24MB)"
        );
        assert!(
            final_heap_mb < 12.0,
            "JSC heap after explicit root gc {final_heap_mb:.2}MB (expected reclaimed <12MB)"
        );
    } else {
        eprintln!("W404A heap assertions SKIPPED: JSGetMemoryUsageStatistics reports no heap bytes");
    }

    drop(root);
    drop(rt);
    assert_eq!(
        live_context_count(),
        0,
        "runtime/context drop must leave no CONTEXTS entries"
    );
}
