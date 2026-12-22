//! KYVELIX-W140A: thread-affinity guard — integration tests.
//!
//! W136A made the shared-world runtime the AOT default: ONE process-wide
//! QuickJS runtime fronts every world of every target. A QuickJS runtime is
//! not thread-safe, so these tests pin down the guard's contract
//! (`crates/jsrt/src/runtime.rs`):
//!
//! 1. **sequential** use from another thread stays LEGAL — the host's tokio
//!    workers legitimately migrate a world between threads under the
//!    per-target mutex (the same reason W82A refreshes the stack guard per
//!    eval), so a hard "created-on == used-on" check would false-positive;
//! 2. **concurrent** use (two threads inside one runtime at the same time)
//!    is caught — `panic!` with a `KYVELIX-W140A` message under the debug
//!    default action, an `EngineError` in-band error under the release
//!    default (`KYVELIX_JS_AFFINITY=panic|error|off` overrides);
//! 3. the same holds through the engine seam for the AOT shared-world
//!    runtime (feature `backend-aot`);
//! 4. worker threads run on their OWN runtime, so a worker executing while
//!    the parent evaluates never trips the guard;
//! 5. the separate-runtime-per-worker policy's RSS cost is measured and
//!    bounded.

use jsrt::workers::spawn_worker;
use jsrt::Runtime;
use serde_json::json;
use std::panic::AssertUnwindSafe;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Render a caught panic payload as a string (panic messages are `&str` or
/// `String`; anything else is reported as opaque).
fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

/// Resident set size in KiB (`/proc/self/statm`, Linux).
fn rss_kb() -> u64 {
    let statm = std::fs::read_to_string("/proc/self/statm").expect("read statm");
    let resident_pages: u64 = statm
        .split_whitespace()
        .nth(1)
        .expect("statm resident field")
        .parse()
        .expect("parse resident pages");
    resident_pages * 4
}

/// Write a worker script to a temp file and return its `file://` URL.
fn worker_script_url(name: &str, source: &str) -> String {
    let path = std::env::temp_dir().join(name);
    std::fs::write(&path, source).expect("write worker script");
    format!("file://{}", path.display())
}

/// The tokio-worker migration pattern: the context is created on the main
/// thread, used on a worker thread, then used on the main thread again —
/// always SEQUENTIALLY (the host serializes worlds with a per-target
/// mutex). The guard must not false-positive on this.
#[test]
fn sequential_use_from_another_thread_is_allowed() {
    let rt = Runtime::new().expect("runtime");
    let mut ctx = rt.new_context().expect("context");
    let main_thread = std::thread::current().id();
    assert_eq!(
        ctx.created_on_thread(),
        main_thread,
        "the audit trail records the creation thread"
    );

    let first = ctx.eval("globalThis.__w140a_migration = 21", "w140a-a.js");
    assert!(first.result.is_ok(), "main-thread eval must work");

    // Move the context to another thread and evaluate there. The main
    // thread is NOT inside the runtime, so this is legal.
    let mut ctx = std::thread::spawn(move || {
        let mut ctx = ctx;
        assert_ne!(std::thread::current().id(), main_thread);
        let out = ctx.eval("globalThis.__w140a_migration * 2", "w140a-b.js");
        assert_eq!(
            out.result.expect("eval on the other thread").value,
            Some(json!(42)),
            "sequential cross-thread use must stay legal"
        );
        ctx
    })
    .join()
    .expect("the other thread joins");

    // ...and back on the main thread.
    let out = ctx.eval("globalThis.__w140a_migration * 2", "w140a-c.js");
    assert_eq!(
        out.result.expect("eval back on main").value,
        Some(json!(42)),
        "the context must still work after the round trip"
    );
    assert_eq!(
        ctx.created_on_thread(),
        main_thread,
        "the creation thread is diagnostics only — it never changes"
    );
}

/// The hazard the guard exists for: a second thread enters the runtime
/// while the first is inside it. The main thread holds the runtime from a
/// host fn (so the overlap is deterministic, not a race), the second thread
/// attempts an eval, and the violation is reported through whichever
/// channel the active action provides:
///
/// * debug default (`Panic`): the second thread's eval panics with a
///   `KYVELIX-W140A ...` message;
/// * release default (`Error`): the eval returns an `EngineError`
///   `ExceptionInfo` carrying the same message.
#[test]
fn concurrent_use_of_one_runtime_is_caught() {
    // The expected panic is asserted through its payload; silence the
    // default hook's stderr noise for the duration of the test.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));

    let rt = Runtime::new().expect("runtime");
    let mut ctx_main = rt.new_context().expect("main context");
    // The violating thread's context is created up front: creating it while
    // the main thread holds the runtime would itself be a violation.
    // `ManuallyDrop` keeps a panic in the violating thread from dropping
    // (and thereby mutating) the context while the main thread is inside
    // the runtime — the context is intentionally leaked for the rest of
    // this short-lived test process.
    let mut ctx_other = std::mem::ManuallyDrop::new(rt.new_context().expect("other context"));

    // Host fn → violator: "the main thread is now inside the runtime".
    let (inside_tx, inside_rx) = mpsc::channel::<()>();
    // Violator → host fn: how the guard refused the entry.
    let (report_tx, report_rx) = mpsc::channel::<String>();
    let inside_tx = Arc::new(Mutex::new(inside_tx));
    let report_rx = Arc::new(Mutex::new(report_rx));

    ctx_main
        .register_fn("__w140a_hold_runtime", 0, move |_ctx, _args| {
            inside_tx
                .lock()
                .expect("inside lock")
                .send(())
                .expect("signal: main is inside");
            let report = report_rx
                .lock()
                .expect("report lock")
                .recv_timeout(Duration::from_secs(15))
                .expect("the violating thread must report back");
            Ok(json!({ "violation": report }))
        })
        .expect("register the hold host fn");

    let violator = std::thread::spawn(move || {
        // Wait until the main thread is provably INSIDE the runtime.
        inside_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("the main thread never entered the runtime");
        let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
            ctx_other.eval("1 + 1", "w140a-violator.js").result
        }));
        let report = match caught {
            Err(payload) => format!("panic: {}", panic_payload_message(&*payload)),
            Ok(Err(exc)) => format!("error: {}: {}", exc.name, exc.message),
            Ok(Ok(value)) => format!("no-violation: {:?}", value.value),
        };
        report_tx.send(report).expect("report the outcome");
    });

    let outcome = ctx_main.eval("__w140a_hold_runtime()", "w140a-hold.js");
    let value = outcome
        .result
        .expect("the hold host fn must not throw")
        .value
        .expect("object result");
    let report = value
        .get("violation")
        .and_then(|v| v.as_str())
        .expect("violation report");
    assert!(
        report.contains("KYVELIX-W140A"),
        "the guard must name the wave in its message: {report}"
    );
    assert!(
        report.contains("thread-affinity violation"),
        "the guard must name the failure mode: {report}"
    );

    violator.join().expect("the violator joins");
    std::panic::set_hook(prev_hook);

    // The slot was released when the hold returned: normal use resumes.
    let after = ctx_main.eval("2 + 2", "w140a-after.js");
    assert_eq!(
        after.result.expect("eval after the hold").value,
        Some(json!(4)),
        "the runtime must be usable again once the holder released it"
    );
}

/// The guard must be held for the WHOLE operation, not just the entry
/// check. `run_jobs` pumps a queued promise job that calls back into a
/// host fn; while that job runs the slot is still held, so a second
/// thread's entry is refused. (Regression guard for the bare-statement
/// pitfall: `if let Err(..) = ctx.enter_affinity()` or
/// `ctx.enter_affinity()?;` as a statement drops the guard at the end of
/// the statement — every entry point must bind it to a name.)
#[test]
fn run_jobs_holds_the_guard_for_the_whole_pump() {
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));

    let rt = Runtime::new().expect("runtime");
    let mut ctx_main = rt.new_context().expect("main context");
    let mut ctx_other = std::mem::ManuallyDrop::new(rt.new_context().expect("other context"));

    let (inside_tx, inside_rx) = mpsc::channel::<()>();
    let (report_tx, report_rx) = mpsc::channel::<String>();
    let inside_tx = Arc::new(Mutex::new(inside_tx));
    let report_rx = Arc::new(Mutex::new(report_rx));
    let observed = Arc::new(Mutex::new(String::new()));
    let observed_in_fn = Arc::clone(&observed);

    ctx_main
        .register_fn("__w140a_job_probe", 0, move |_ctx, _args| {
            inside_tx
                .lock()
                .expect("inside lock")
                .send(())
                .expect("signal: the pump is inside");
            let report = report_rx
                .lock()
                .expect("report lock")
                .recv_timeout(Duration::from_secs(15))
                .expect("the violating thread must report back");
            *observed_in_fn.lock().expect("observed lock") = report.clone();
            Ok(json!({ "violation": report }))
        })
        .expect("register the job probe");

    let queued = ctx_main.eval(
        "Promise.resolve().then(function () { return __w140a_job_probe(); });",
        "w140a-queue.js",
    );
    assert!(queued.result.is_ok(), "queueing the job must work");

    let violator = std::thread::spawn(move || {
        inside_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("the pump never reached the job");
        let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
            ctx_other.eval("1 + 1", "w140a-jobs-violator.js").result
        }));
        let report = match caught {
            Err(payload) => format!("panic: {}", panic_payload_message(&*payload)),
            Ok(Err(exc)) => format!("error: {}: {}", exc.name, exc.message),
            Ok(Ok(value)) => format!("no-violation: {:?}", value.value),
        };
        report_tx.send(report).expect("report the outcome");
    });

    let pumped = ctx_main.run_jobs().expect("the job pump must succeed");
    assert!(pumped >= 1, "the queued job must have run ({pumped} jobs)");

    let report = observed.lock().expect("observed lock").clone();
    assert!(
        report.contains("KYVELIX-W140A"),
        "run_jobs must hold the guard for the whole pump: {report}"
    );

    violator.join().expect("the violator joins");
    std::panic::set_hook(prev_hook);
}

/// The same hazard through the engine seam on the AOT **shared-world
/// runtime**: two `new_runtime` handles are the SAME process-wide runtime
/// (W136A N1), so contexts created from them race exactly like two
/// contexts of one `Runtime`. The violation must surface as a seam error
/// (`JsError` naming `EngineError`) or a panic, never as silent corruption.
#[cfg(feature = "backend-aot")]
#[test]
fn concurrent_use_of_the_shared_world_runtime_is_caught() {
    use jsrt::backends::aot::AotEngine;
    use jsrt::engine::{JsContextHandle as _, JsEngine as _, JsRuntimeHandle as _};

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));

    let engine = AotEngine::new();
    let options = jsrt::engine::RuntimeOptions::default();
    // Both handles front the ONE process-wide shared runtime.
    let rt1 = engine.new_runtime(options.clone()).expect("runtime 1");
    let rt2 = engine.new_runtime(options).expect("runtime 2");

    let mut ctx1 = rt1.new_context().expect("context 1");
    let mut ctx2 = std::mem::ManuallyDrop::new(rt2.new_context().expect("context 2"));

    let (inside_tx, inside_rx) = mpsc::channel::<()>();
    let (report_tx, report_rx) = mpsc::channel::<String>();
    let inside_tx = Arc::new(Mutex::new(inside_tx));
    let report_rx = Arc::new(Mutex::new(report_rx));

    ctx1.register_fn(
        "__w140a_hold_shared",
        0,
        Box::new(move |_ctx, _args| {
            inside_tx
                .lock()
                .expect("inside lock")
                .send(())
                .expect("signal: inside");
            let report = report_rx
                .lock()
                .expect("report lock")
                .recv_timeout(Duration::from_secs(15))
                .expect("the violating thread must report back");
            Ok(json!({ "violation": report }))
        }),
    )
    .expect("register the hold host fn");

    let violator = std::thread::spawn(move || {
        inside_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("the main thread never entered the runtime");
        let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
            ctx2.eval("1 + 1", "w140a-shared-violator.js")
                .map(|v| v.to_display_string())
                .map_err(|e| format!("{e:?}"))
        }));
        let report = match caught {
            Err(payload) => format!("panic: {}", panic_payload_message(&*payload)),
            Ok(Ok(value)) => format!("no-violation: {value}"),
            Ok(Err(err)) => format!("error: {err}"),
        };
        report_tx.send(report).expect("report the outcome");
    });

    let outcome = ctx1
        .eval("__w140a_hold_shared()", "w140a-shared-hold.js")
        .expect("the hold host fn must not throw");
    let report = outcome
        .to_json()
        .get("violation")
        .and_then(|v| v.as_str())
        .expect("violation report")
        .to_string();
    assert!(
        report.contains("KYVELIX-W140A"),
        "the shared-world runtime must be guarded too: {report}"
    );

    violator.join().expect("the violator joins");
    std::panic::set_hook(prev_hook);
}

/// Worker threads run on their OWN runtime (`workers.rs` creates one per
/// worker thread), so a worker executing while the parent evaluates must
/// never trip the guard. The worker busy-loops for a fixed window while
/// the main thread evaluates on its own runtime; if the two shared a
/// runtime, the guard would fire (panic in debug) and this test fails.
#[test]
fn worker_threads_run_on_their_own_runtime() {
    let script = r#"
        var started = Date.now();
        while (Date.now() - started < 500) { /* time-bounded spin */ }
        self.postMessage({ done: true });
    "#;
    let url = worker_script_url("w140a_worker_spin.js", script);
    let (handle, _host_runtime) = spawn_worker(&url, None).expect("spawn worker");

    let rt = Runtime::new().expect("runtime");
    let mut ctx = rt.new_context().expect("context");

    let mut evals: u32 = 0;
    let mut done = None;
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let out = ctx.eval("1 + 1", "w140a-probe.js");
        assert!(
            out.result.is_ok(),
            "a main-thread eval must never trip the guard while a worker runs"
        );
        evals += 1;
        if let Some(msg) = handle.wait(Some(Duration::from_millis(2))) {
            done = Some(msg);
            break;
        }
    }

    let done = done.expect("the worker must finish its busy loop");
    assert_eq!(done["done"], json!(true));
    assert!(
        evals > 5,
        "the main thread must have evaluated while the worker ran ({evals} evals)"
    );
    handle.terminate();
    let _ = std::fs::remove_file(std::path::Path::new(&url[7..]));
}

/// RSS cost of the separate-runtime-per-worker policy: each worker gets its
/// own runtime on its own thread (plus the host-side runtime handle
/// `spawn_worker` returns). Measured as the RSS delta over a warmed-up
/// baseline, asserted under a loose bound so a regression (e.g. a worker
/// silently reusing a shared runtime, or an unbounded per-worker heap)
/// fails the suite.
#[test]
fn per_worker_runtime_rss_cost_is_bounded() {
    // Warmup: absorb one-time costs (first runtime/context, first worker
    // thread + its runtime) so the delta is the per-worker cost.
    let warm_rt = Runtime::new().expect("warmup runtime");
    {
        let mut warm = warm_rt.new_context().expect("warmup context");
        assert!(warm
            .eval_value("globalThis.__w140a_warm = 1", "warmup.js")
            .is_ok());
    }
    let warm_url = worker_script_url("w140a_worker_warm.js", "self.postMessage({ ready: true });");
    let (warm_handle, _warm_host_rt) =
        spawn_worker(&warm_url, None).expect("warmup worker");
    assert_eq!(
        warm_handle
            .wait(Some(Duration::from_secs(10)))
            .expect("warmup worker ready")["ready"],
        json!(true)
    );
    warm_handle.terminate();
    drop(warm_rt);
    let _ = std::fs::remove_file(std::path::Path::new(&warm_url[7..]));

    let baseline_kb = rss_kb();

    const N: usize = 4;
    let mut handles = Vec::new();
    let mut host_runtimes = Vec::new();
    for i in 0..N {
        let url = worker_script_url(
            &format!("w140a_worker_rss_{i}.js"),
            &format!("self.postMessage({{ ready: true, worker: {i} }});"),
        );
        let (handle, host_rt) = spawn_worker(&url, None).expect("spawn worker");
        let msg = handle.wait(Some(Duration::from_secs(10))).expect("worker ready");
        assert_eq!(msg["ready"], json!(true));
        handles.push(handle);
        host_runtimes.push(host_rt);
        let _ = std::fs::remove_file(std::path::Path::new(&url[7..]));
    }

    let after_kb = rss_kb();
    let delta_kb = after_kb.saturating_sub(baseline_kb);
    let per_worker_kb = delta_kb / N as u64;
    println!(
        "W140A worker-runtime RSS: baseline {baseline_kb} KiB -> {after_kb} KiB for {N} workers \
         (+{delta_kb} KiB total, ~{per_worker_kb} KiB per worker; each worker = one worker-thread \
         runtime + one host-side runtime handle + thread stack)"
    );
    assert!(
        per_worker_kb <= 16 * 1024,
        "per-worker runtime RSS must stay bounded: {per_worker_kb} KiB"
    );

    for handle in handles {
        handle.terminate();
    }
    drop(host_runtimes);
}