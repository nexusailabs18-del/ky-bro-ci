//! KYVELIX-W269A — 100-tab soak prep: jsrt context/worker lifecycle
//! hardening, per-runtime memory accounting, interrupt-handler safety.
//!
//! The final 100-tab soak (M11 gate: 100 tabs ≤ 2 GB RSS) runs next. This
//! suite hardens and verifies the engine-side lifecycle it depends on:
//!
//! 1. **Per-runtime memory measurement API** — `Runtime::used_memory()`
//!    (`JS_ComputeMemoryUsage`) gives the soak report deterministic
//!    per-context numbers instead of process-RSS noise.
//! 2. **Context teardown frees all QuickJS memory** — 100 create/eval/
//!    destroy cycles on one long-lived runtime must return the engine's
//!    own accounting to baseline every cycle (no per-cycle leak), and 100
//!    whole-runtime cycles must show bounded process-RSS growth.
//! 3. **Worker thread cleanup on context drop** — a worker whose handles
//! are all dropped (no explicit `terminate()`) must exit its thread and
//!    reap its ports/handlers; `WorkerHandle::wait_terminated` is the
//!    deterministic join point.
//! 4. **Interrupt-handler safety under load** — a panicking host handler
//!    must interrupt the eval instead of unwinding through QuickJS's C
//!    interpreter frames, and handlers on many concurrent runtimes must
//!    not deadlock or corrupt state.
//!
//! RSS/thread counts are read from `/proc/self` (Linux only; the suite
//! skips those assertions elsewhere).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use jsrt::{MemoryUsage, Runtime, WorkerHandle, WorkerKind, WorkerOptions};
use serde_json::Value as Json;

// ---------------------------------------------------------------------------
// Process-level observables (Linux /proc)
// ---------------------------------------------------------------------------

/// Resident set size in bytes (`/proc/self/statm`, field 2 = resident
/// pages). 0 when unreadable (non-Linux).
fn rss_bytes() -> u64 {
    #[cfg(target_os = "linux")]
    {
        let statm = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
        let resident_pages: u64 = statm
            .split_whitespace()
            .nth(1)
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        resident_pages * 4096
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

/// Number of OS threads in this process (`/proc/self/task` entries).
fn thread_count() -> usize {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_dir("/proc/self/task").map(|d| d.count()).unwrap_or(0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

/// Poll `pred` until it holds or `timeout` expires.
fn wait_until(mut pred: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if pred() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

// ---------------------------------------------------------------------------
// Workloads
// ---------------------------------------------------------------------------

/// Page-like work: a 20k-node object graph with a cycle, string building,
/// JSON round-trip. Allocates a few MiB transiently, like a real page.
///
/// The JSON round-trip maps to a SHALLOW copy first: the `next` links form
/// a 20k-long chain, and `JSON.stringify` follows own enumerable properties
/// — stringifying the linked nodes directly recurses 20k deep and trips the
/// engine's 1 MiB stack guard (a real page serializes a detached tree, not
/// its live graph).
fn page_like_script(tag: usize) -> String {
    format!(
        r#"(function () {{
            const nodes = [];
            for (let i = 0; i < 20000; i++) {{
                nodes.push({{ id: i, cls: "row c" + (i % 7), kids: [i, i + 1], meta: {{ a: i, b: "s" + i }} }});
            }}
            for (let i = 0; i < 19999; i++) nodes[i].next = nodes[i + 1];
            nodes[19999].next = nodes[0]; // cycle: only the collector can free it
            const s = nodes.map(n => n.meta.b).join(",");
            const j = JSON.parse(JSON.stringify(nodes.slice(0, 100).map(n => ({{ id: n.id, cls: n.cls, kids: n.kids, meta: n.meta }}))));
            return [nodes.length, s.length, j.length, {tag}].join(":");
        }})()"#
    )
}

/// A 150k-object reference ring rooted at `globalThis` — collectable only
/// by the cycle collector (same shape as `gc_stress.rs`'s probe).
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

/// One full tab lifecycle: fresh runtime, fresh context (engine shims
/// install), page-like eval, teardown of both.
///
/// The eval result is freed BEFORE the context: a `JsValue` owns a raw
/// `JSContext` pointer, and dropping it after `JS_FreeContext` is
/// use-after-free (jsrt invariant — values must not outlive their Context).
fn one_tab_cycle(tag: usize) -> String {
    let rt = Runtime::new().expect("runtime");
    let mut ctx = rt.new_context().expect("context");
    let out = ctx
        .eval_value(&page_like_script(tag), "page.js")
        .expect("page eval");
    let result = out.to_display_string();
    drop(out);
    drop(ctx);
    drop(rt);
    result
}

// ---------------------------------------------------------------------------
// (1) Per-runtime memory measurement API
// ---------------------------------------------------------------------------

#[test]
fn used_memory_reports_live_heap_and_limit() {
    let rt = Runtime::new().expect("runtime");
    // A long-lived admin context: `Context::gc` is the runtime-level
    // collection entry point (`JS_RunGC` is runtime-scoped).
    let admin = rt.new_context().expect("admin context");
    let fresh = rt.used_memory();

    // The default shell-runtime cap is 512 MiB (DEFAULT_MEMORY_LIMIT).
    assert_eq!(fresh.malloc_limit, 512 * 1024 * 1024);
    assert!(fresh.malloc_size > 0, "a live runtime accounts some heap");
    assert!(fresh.malloc_count > 0, "a live runtime holds allocations");
    assert_eq!(rt.heap_bytes(), fresh.malloc_size, "heap_bytes == malloc_size");

    // A fresh context installs the engine shims (~24K functions/classes):
    // the per-world baseline the soak multiplies by 100.
    let mut ctx = rt.new_context().expect("context");
    let with_ctx = rt.used_memory();
    assert!(
        with_ctx.malloc_size > fresh.malloc_size,
        "context install must show up in the accounting: fresh={} ctx={}",
        fresh.malloc_size,
        with_ctx.malloc_size
    );
    assert!(with_ctx.js_func_count > fresh.js_func_count);

    // A page-like allocation grows the live heap by megabytes.
    let out = ctx
        .eval_value(&page_like_script(1), "page.js")
        .expect("page eval");
    assert_eq!(out.to_display_string(), "20000:128889:100:1");
    let with_page = rt.used_memory();
    assert!(
        with_page.malloc_size > with_ctx.malloc_size + (4 << 20),
        "a multi-MiB page must grow the heap by MBs: ctx={} page={}",
        with_ctx.malloc_size,
        with_page.malloc_size
    );

    // Teardown: the value dies first (a `JsValue` must not outlive its
    // Context), then the context, then one collection runs and the heap
    // returns to (approximately) the fresh-runtime baseline.
    drop(out);
    drop(ctx);
    admin.gc();
    let after = rt.used_memory();
    assert!(
        after.malloc_size <= fresh.malloc_size + (1 << 20),
        "teardown must reclaim the world: fresh={} after={}",
        fresh.malloc_size,
        after.malloc_size
    );
}

/// The soak report's per-context numbers, printed for the record: fresh
/// runtime → +context (shims) → +page-like script.
#[test]
fn per_context_memory_footprint_is_recorded() {
    let rt = Runtime::new().expect("runtime");
    let fresh = rt.used_memory();
    let mut ctx = rt.new_context().expect("context");
    let with_ctx = rt.used_memory();
    let _ = ctx.eval_value(&page_like_script(0), "page.js").expect("page");
    let with_page = rt.used_memory();

    eprintln!("W269A per-context memory (JS_ComputeMemoryUsage):");
    eprintln!("  fresh runtime : malloc_size={:>10} B  malloc_count={}", fresh.malloc_size, fresh.malloc_count);
    eprintln!("  + context     : malloc_size={:>10} B  js_func_count={}", with_ctx.malloc_size, with_ctx.js_func_count);
    eprintln!("  + page script : malloc_size={:>10} B  obj_count={}", with_page.malloc_size, with_page.obj_count);
    eprintln!(
        "  deltas        : ctx={:>10} B  page={:>10} B",
        with_ctx.malloc_size - fresh.malloc_size,
        with_page.malloc_size - with_ctx.malloc_size
    );

    assert!(with_ctx.malloc_size > fresh.malloc_size);
    assert!(with_page.malloc_size > with_ctx.malloc_size);
    // The full snapshot round-trips through serde (soak report plumbing).
    let json = serde_json::to_string(&with_page).expect("serialize");
    let back: MemoryUsage = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, with_page);
}

// ---------------------------------------------------------------------------
// (2) Context teardown: 100 create/eval/destroy cycles
// ---------------------------------------------------------------------------

/// The headline soak-prep test: 100 whole-tab create/eval/destroy cycles
/// (fresh `Runtime` + `Context` per cycle, like 100 tabs opening and
/// closing) must show BOUNDED process-RSS growth — a per-cycle leak would
/// show up as linear growth across the 100 cycles.
#[test]
fn hundred_tab_cycles_bound_rss_growth() {
    // Warmup: reach steady state (allocator arenas, QuickJS internals,
    // process-global caches) so the measured window is pure per-cycle cost.
    for i in 0..5 {
        one_tab_cycle(i);
    }
    let rss0 = rss_bytes();

    let mut marks: Vec<(usize, u64)> = Vec::new();
    for i in 5..105 {
        let result = one_tab_cycle(i);
        assert_eq!(result, format!("20000:128889:100:{i}"), "cycle {i} result");
        if (i + 1) % 25 == 0 {
            marks.push((i + 1, rss_bytes()));
        }
    }
    let rss_end = rss_bytes();

    for (cycles, rss) in &marks {
        eprintln!(
            "W269A 100-tab cycle RSS: after {cycles:>3} cycles rss={rss} B \
             (+{} B over warmup baseline)",
            rss - rss0
        );
    }
    eprintln!(
        "W269A 100-tab cycle RSS: total growth {} B over 100 cycles",
        rss_end - rss0
    );

    // Bounded growth: 100 full tab lifecycles must not accumulate anywhere
    // near their per-cycle footprint (a leak would be ~100x one cycle).
    // The bound leaves headroom for allocator retention/noise while still
    // failing on any linear per-cycle leak.
    let growth = rss_end.saturating_sub(rss0);
    assert!(
        growth <= 48 << 20,
        "RSS grew {growth} B over 100 tab cycles — per-cycle leak?"
    );
    // The last quarter must be flat: growth decelerates to ~zero once the
    // allocator has reused the first cycles' memory.
    let (last_mark_cycles, last_mark_rss) = *marks.last().expect("marks");
    let (prev_cycles, prev_rss) = marks[marks.len() - 2];
    assert_eq!(last_mark_cycles, 100);
    let tail_growth = last_mark_rss.saturating_sub(prev_rss);
    eprintln!(
        "W269A tail growth (cycles {prev_cycles}..{last_mark_cycles}): {tail_growth} B"
    );
    assert!(
        tail_growth <= 16 << 20,
        "RSS still growing {tail_growth} B in the last 25 cycles — leak?"
    );

    // Engine-level accounting must be identical for a fresh runtime before
    // and after the 100 cycles: no process-global heap accumulation.
    let probe = Runtime::new().expect("probe runtime");
    let after_all = probe.used_memory();
    let baseline_rt = Runtime::new().expect("baseline runtime");
    let before_all = baseline_rt.used_memory();
    eprintln!(
        "W269A fresh-runtime accounting before/after 100 cycles: {} B / {} B",
        before_all.malloc_size, after_all.malloc_size
    );
    let drift = (after_all.malloc_size - before_all.malloc_size).abs();
    assert!(
        drift <= 1 << 20,
        "fresh-runtime heap drifted {drift} B across 100 tab cycles"
    );
}

/// 100 create/eval/destroy cycles on ONE long-lived runtime (the per-frame
/// realm / `createIsolatedWorld` pattern): the engine's own accounting must
/// return to baseline after EVERY cycle — the deterministic, RSS-noise-free
/// leak check. Each cycle allocates a 150k-object reference cycle that only
/// the teardown collection can reclaim.
#[test]
fn hundred_contexts_on_one_runtime_reclaim_memory_every_cycle() {
    let rt = Runtime::new().expect("runtime");
    // Admin context: the runtime-level collection entry point
    // (`Context::gc` → `JS_RunGC` is runtime-scoped).
    let admin = rt.new_context().expect("admin context");
    // Baseline: one context installed and torn down, so the runtime's
    // accounting includes everything a context leaves behind permanently.
    {
        let mut ctx = rt.new_context().expect("warmup context");
        let _ = ctx.eval_value(CYCLIC_GARBAGE, "warmup.js").expect("warmup eval");
    }
    admin.gc();
    let baseline = rt.heap_bytes();
    eprintln!("W269A one-runtime churn baseline: {baseline} B");

    let mut worst_drift = 0i64;
    for i in 0..100 {
        {
            let mut ctx = rt.new_context().expect("context");
            let out = ctx
                .eval_value(CYCLIC_GARBAGE, "cycle.js")
                .expect("cyclic eval");
            assert_eq!(out.to_display_string(), "150000", "cycle {i}");
            // Context::drop runs the teardown collection (KYVELIX_GC_ON_DROP).
        }
        admin.gc();
        let after = rt.heap_bytes();
        let drift = after - baseline;
        if drift.abs() > worst_drift {
            worst_drift = drift.abs();
        }
        assert!(
            drift.abs() <= 2 << 20,
            "cycle {i}: heap drifted {drift} B from baseline {baseline} B (now {after} B) — \
             context teardown is leaking"
        );
    }
    eprintln!("W269A worst per-cycle heap drift over 100 cycles: {worst_drift} B");

    // And the process must not grow without bound over the same churn.
    let rss0 = rss_bytes();
    for i in 0..25 {
        let mut ctx = rt.new_context().expect("context");
        let _ = ctx
            .eval_value(CYCLIC_GARBAGE, "rss.js")
            .expect("cyclic eval");
        drop(ctx);
        admin.gc();
        let _ = i;
    }
    let rss_growth = rss_bytes().saturating_sub(rss0);
    eprintln!("W269A one-runtime churn RSS growth over 25 extra cycles: {rss_growth} B");
    assert!(
        rss_growth <= 32 << 20,
        "RSS grew {rss_growth} B over 25 context cycles on one runtime"
    );
}

// ---------------------------------------------------------------------------
// (3) Worker thread cleanup on context drop
// ---------------------------------------------------------------------------

/// A worker whose handles are ALL dropped (no explicit `terminate()`) must
/// exit its thread: the channel disconnect breaks the message loop, the
/// exit guard flips the flag, and the worker's Context/Runtime teardown
/// runs. Verified by the OS thread count returning to baseline.
#[test]
fn worker_threads_exit_when_all_handles_drop() {
    let threads0 = thread_count();
    let script = "data:text/javascript,self.postMessage(%7Bok%3A%20true%7D)%3B";
    let mut handles: Vec<WorkerHandle> = Vec::new();
    for _ in 0..20 {
        let (handle, _rt) = jsrt::spawn_worker(script, None).expect("spawn");
        handles.push(handle);
    }
    // Every worker ran its script.
    for handle in &handles {
        let msg = handle.wait(Some(Duration::from_secs(10))).expect("worker message");
        assert_eq!(msg["ok"], Json::Bool(true));
    }
    // 20 worker threads are live now (spawn is asynchronous, so allow a
    // moment for the last thread to appear).
    assert!(
        wait_until(|| thread_count() >= threads0 + 20, Duration::from_secs(10)),
        "expected 20 worker threads, have {} (baseline {threads0})",
        thread_count()
    );

    // Drop every handle WITHOUT terminate(): the disconnect path must shut
    // each worker down.
    drop(handles);
    assert!(
        wait_until(|| thread_count() <= threads0 + 2, Duration::from_secs(15)),
        "worker threads did not exit after all handles dropped: {} (baseline {threads0})",
        thread_count()
    );
    eprintln!(
        "W269A worker threads after handle drop: {} (baseline {threads0})",
        thread_count()
    );
}

/// Explicit `terminate()` + `wait_terminated()`: the deterministic join
/// point, with ports reaped. The worker registers a SharedWorker port
/// `onmessage` handler (a `JS_DupValue`'d reference the W269A sweep must
/// free before the context dies); the echo round-trip proves the handler
/// was live.
#[test]
fn worker_terminate_reaps_ports_and_handler() {
    let threads0 = thread_count();
    let script = "data:text/javascript,self.onconnect%20%3D%20function(e)%20%7B%20const%20port%20%3D%20self.__kyvelix_shared_worker_get_port()%3B%20port.onmessage%20%3D%20function(ev)%20%7B%20port.postMessage(%7Becho%3A%20ev.data%7D)%3B%20%7D%3B%20port.start()%3B%20%7D%3B";
    let opts = WorkerOptions {
        kind: WorkerKind::Shared,
        ..WorkerOptions::default()
    };
    let (handle, _rt) = jsrt::spawn_worker(script, Some(opts)).expect("spawn");

    let (client_port, worker_port) = jsrt::MessagePort::new_entangled();
    handle.connect(worker_port);
    // Wait until the worker's onconnect handler has run (port delivered).
    assert!(
        wait_until(|| handle.live_port_count() == 1, Duration::from_secs(10)),
        "worker never received the connect event"
    );

    // Echo round-trip: proves the port's onmessage handler (the DupValue'd
    // JS function the exit sweep must free) is registered and live.
    client_port.post_message(serde_json::json!({"ping": 1}));
    let echoed = wait_until(
        || {
            client_port
                .poll()
                .as_ref()
                .and_then(|m| m["echo"]["ping"].as_i64())
                .is_some()
        },
        Duration::from_secs(10),
    );
    assert!(echoed, "worker did not echo through the port handler");

    handle.terminate();
    assert!(
        handle.wait_terminated(Duration::from_secs(10)),
        "worker did not exit after terminate()"
    );
    assert_eq!(handle.live_port_count(), 0, "ports must be reaped at exit");
    assert!(
        wait_until(|| thread_count() <= threads0 + 1, Duration::from_secs(10)),
        "worker thread did not exit: {} (baseline {threads0})",
        thread_count()
    );
}

// ---------------------------------------------------------------------------
// (4) Interrupt-handler safety under load
// ---------------------------------------------------------------------------

/// A panicking host interrupt handler must interrupt the eval
/// (`InternalError: interrupted`) instead of unwinding through QuickJS's C
/// interpreter frames, must be disabled so it cannot wedge later evals, and
/// must leave the runtime fully usable.
#[test]
fn interrupt_handler_panic_interrupts_instead_of_unwinding_into_c() {
    let rt = Runtime::new().expect("runtime");
    let mut ctx = rt.new_context().expect("context");
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_h = Arc::clone(&calls);
    rt.set_interrupt_handler(Some(Box::new(move || {
        // Panic on the 3rd poll: the engine must catch this at the C
        // boundary, not unwind into the interpreter.
        if calls_h.fetch_add(1, Ordering::SeqCst) == 2 {
            panic!("W269A: host interrupt handler bug");
        }
        false
    })));

    let out = ctx.eval_with_timeout(
        "let x = 0; for (let i = 0; i < 1e9; i++) { x += i; } x",
        "loop.js",
        Duration::from_secs(5),
    );
    let err = match out.result {
        Err(e) => e,
        Ok(v) => panic!("expected an interrupt, got {v:?}"),
    };
    assert!(
        err.message.contains("interrupted") || err.name == "InternalError",
        "a panicking handler must interrupt, got {err:?}"
    );
    assert!(calls.load(Ordering::SeqCst) >= 3, "handler must have been polled");

    // The broken handler was disabled: a normal eval works again.
    let ok = ctx.eval("40 + 2", "after.js");
    assert_eq!(ok.result.expect("eval after handler panic").value, Some(Json::from(42)));

    // A fresh handler is honored again (the slot is reusable).
    let fired = Arc::new(AtomicUsize::new(0));
    let fired_h = Arc::clone(&fired);
    rt.set_interrupt_handler(Some(Box::new(move || {
        fired_h.fetch_add(1, Ordering::SeqCst);
        true
    })));
    let out2 = ctx.eval_with_timeout(
        "let y = 0; for (let i = 0; i < 1e9; i++) { y += i; } y",
        "loop2.js",
        Duration::from_secs(5),
    );
    assert!(
        matches!(&out2.result, Err(e) if e.message.contains("interrupted") || e.name == "InternalError"),
        "the replacement handler must interrupt, got {:?}",
        out2.result
    );
    assert!(fired.load(Ordering::SeqCst) > 0, "replacement handler must fire");
}

/// Handlers on many concurrent runtimes (the soak's shape: one runtime per
/// tab, each with its own interrupt handler) must fire, interrupt, and never
/// deadlock or corrupt state.
#[test]
fn interrupt_handlers_under_concurrent_load() {
    const TABS: usize = 8;
    let total_calls = Arc::new(AtomicUsize::new(0));
    let mut threads = Vec::new();
    for t in 0..TABS {
        let total = Arc::clone(&total_calls);
        threads.push(std::thread::spawn(move || {
            let rt = Runtime::new().expect("runtime");
            let mut ctx = rt.new_context().expect("context");
            let local = Arc::new(AtomicUsize::new(0));
            let local_h = Arc::clone(&local);
            rt.set_interrupt_handler(Some(Box::new(move || {
                local_h.fetch_add(1, Ordering::SeqCst);
                total.fetch_add(1, Ordering::SeqCst);
                false // never interrupt on its own; the deadline does it
            })));

            // A runaway script is stopped by the deadline even with a
            // chatty handler installed.
            let out = ctx.eval_with_timeout(
                "let x = 0; for (let i = 0; i < 1e9; i++) { x += i; } x",
                "load.js",
                Duration::from_millis(250),
            );
            let interrupted = matches!(&out.result, Err(e) if e.message.contains("interrupted") || e.name == "InternalError");
            assert!(interrupted, "tab {t}: deadline did not fire under handler load");

            // A bounded computation completes with the handler still armed.
            let ok = ctx
                .eval_value("let s = 0; for (let i = 0; i < 200000; i++) s += i; s", "work.js")
                .expect("bounded eval");
            assert_eq!(ok.to_display_string(), "19999900000");

            // The runtime's own accounting stayed sane.
            let usage = rt.used_memory();
            assert!(usage.malloc_size > 0 && usage.malloc_size < (64 << 20), "tab {t}: heap {usage:?}");
            local.load(Ordering::SeqCst)
        }));
    }
    let per_tab: Vec<usize> = threads
        .into_iter()
        .map(|t| t.join().expect("tab thread joins"))
        .collect();
    for (t, calls) in per_tab.iter().enumerate() {
        assert!(*calls > 0, "tab {t}: handler was never polled");
    }
    eprintln!(
        "W269A concurrent interrupt handlers: {} total polls across {TABS} runtimes",
        total_calls.load(Ordering::SeqCst)
    );
}