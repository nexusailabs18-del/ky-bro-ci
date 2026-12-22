//! KYVELIX-W488A — async host-call benchmark (QuickJS + JSC).
//!
//! Measures:
//! 1. host-call overhead: sync `register_fn` vs async submit vs full
//!    round-trip (submit + pump + promise resolution);
//! 2. concurrent pending async calls across 25 contexts (JSC: one shared
//!    context group — the W461A/W481A worst case);
//! 3. memory per pending call (Rust-only pending table and JS promise+Map).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jsrt::async_host::{
    completion_struct_bytes, install_async_host_bridge, pending_call_struct_bytes, AsyncCall,
    AsyncHostCalls,
};
use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle, RuntimeOptions};
use serde_json::{json, Value};

const A: &str = "globalThis[Symbol.for('kyvelix.internal')].__kyvelix_async";

fn rss_bytes() -> u64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: u64 = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            return kb * 1024;
        }
    }
    0
}

fn eval_str(ctx: &mut dyn JsContextHandle, expr: &str) -> String {
    let code = format!("String({expr})");
    let v = ctx.eval_and_run_jobs(&code, "w488a-bench.js").expect("eval");
    v.to_json().as_str().unwrap_or("").to_string()
}

fn bench_overhead(name: &str, rt: Arc<dyn JsRuntimeHandle>) {
    let mut ctx = rt.new_context().expect("ctx");
    let calls = AsyncHostCalls::new();
    calls.register_handler("noop", |call, args| {
        call.complete(args.first().cloned().unwrap_or(Value::Null));
        Ok(())
    });
    install_async_host_bridge(&mut *ctx, calls.clone()).expect("install");
    ctx.register_fn(
        "sync_noop",
        1,
        Box::new(|_ctx, args| Ok(args.first().map(|a| a.to_json()).unwrap_or(Value::Null))),
    )
    .expect("sync fn");

    // Warmup.
    let _ = ctx.eval("(function(){var A=globalThis[Symbol.for('kyvelix.internal')].__kyvelix_async;for(var i=0;i<100;i++){sync_noop(i);A.callWithId('noop',[i]);}})()", "warm");
    let _ = ctx.run_jobs();

    const N: usize = 2_000;
    // 1. sync host fn: N calls in one JS loop.
    let t = Instant::now();
    let _ = ctx
        .eval(
            &format!("(function(){{var s=0;for(var i=0;i<{N};i++)s+=sync_noop(i);return s;}})()"),
            "sync-bench",
        )
        .expect("sync bench");
    let sync_ns = t.elapsed().as_nanos() as f64 / N as f64;

    // 2. async submit-only: N calls, handler completes synchronously (queues
    //    N completions; no pump yet).
    let t = Instant::now();
    let _ = ctx
        .eval(
            &format!("(function(){{var A={A};for(var i=0;i<{N};i++)A.callWithId('noop',[i]);}})()"),
            "async-submit-bench",
        )
        .expect("async submit bench");
    let submit_ns = t.elapsed().as_nanos() as f64 / N as f64;
    assert_eq!(calls.queued_count(), N);

    // 3. pump all N completions + resolve N promises + microtasks.
    let t = Instant::now();
    let mut pumps = 0usize;
    loop {
        let _ = ctx.run_jobs();
        pumps += 1;
        if eval_str(&mut *ctx, &format!("{A}.pendingCount()")) == "0" {
            break;
        }
        if pumps > 100 {
            panic!("pump did not drain");
        }
    }
    let pump_ns = t.elapsed().as_nanos() as f64 / N as f64;
    let full_ns = submit_ns + pump_ns;

    // 4. single-call round-trip (eval + run_jobs), M calls.
    const M: usize = 2_000;
    let t = Instant::now();
    for i in 0..M {
        let _ = ctx
            .eval(
                &format!("(function(){{var A={A};A.call('noop',[{i}]);}})()"),
                "rt-bench",
            )
            .expect("rt eval");
        let _ = ctx.run_jobs();
    }
    let rt_ns = t.elapsed().as_nanos() as f64 / M as f64;

    // 5. pending + complete from Rust: N calls held, then completed, pumped.
    let held: Arc<Mutex<Vec<AsyncCall>>> = Arc::new(Mutex::new(Vec::new()));
    let held2 = held.clone();
    calls.register_handler("hold", move |call, _args| {
        held2.lock().unwrap().push(call);
        Ok(())
    });
    let t = Instant::now();
    let _ = ctx
        .eval(
            &format!("(function(){{var A={A};for(var i=0;i<{N};i++)A.callWithId('hold',[i]);}})()"),
            "hold-bench",
        )
        .expect("hold bench");
    let hold_submit_ns = t.elapsed().as_nanos() as f64 / N as f64;
    let t = Instant::now();
    {
        let mut h = held.lock().unwrap();
        for (i, call) in h.drain(..).enumerate() {
            call.complete(json!(i));
        }
    }
    let complete_ns = t.elapsed().as_nanos() as f64 / N as f64;
    let t = Instant::now();
    let _ = ctx.run_jobs();
    let hold_pump_ns = t.elapsed().as_nanos() as f64 / N as f64;
    assert_eq!(eval_str(&mut *ctx, &format!("{A}.pendingCount()")), "0");

    // Empty run_jobs overhead: bridge installed (idle) vs plain context.
    let t = Instant::now();
    for _ in 0..100_000 {
        let _ = ctx.run_jobs();
    }
    let rj_bridge_ns = t.elapsed().as_nanos() as f64 / 100_000.0;
    let mut plain = rt.new_context().expect("plain ctx");
    let t = Instant::now();
    for _ in 0..100_000 {
        let _ = plain.run_jobs();
    }
    let rj_plain_ns = t.elapsed().as_nanos() as f64 / 100_000.0;

    eprintln!(
        "[W488A] {name} overhead ns/call: sync={sync_ns:.0} async_submit={submit_ns:.0} async_pump={pump_ns:.0} async_full={full_ns:.0} roundtrip={rt_ns:.0} hold_submit={hold_submit_ns:.0} complete={complete_ns:.0} hold_pump={hold_pump_ns:.0} run_jobs_empty_plain={rj_plain_ns:.0} run_jobs_empty_bridge={rj_bridge_ns:.0}"
    );
}

#[allow(unused_variables)]
fn heap_bytes(ctx: &dyn JsContextHandle, rt: &dyn JsRuntimeHandle) -> Option<u64> {
    if let Some(h) = rt.heap_bytes() {
        return Some(h);
    }
    #[cfg(feature = "backend-jsc")]
    if let Some(j) = ctx.as_any().downcast_ref::<jsrt::backends::jsc::JscContext>() {
        return j.heap_stats().map(|h| h.heap_size);
    }
    None
}

fn bench_memory(name: &str, make_rt: impl Fn() -> Arc<dyn JsRuntimeHandle>) {
    let rt = make_rt();
    let mut ctx = rt.new_context().expect("ctx");
    let calls = AsyncHostCalls::new();
    let held: Arc<Mutex<Vec<AsyncCall>>> = Arc::new(Mutex::new(Vec::new()));
    let held2 = held.clone();
    calls.register_handler("hold", move |call, _args| {
        held2.lock().unwrap().push(call);
        Ok(())
    });
    install_async_host_bridge(&mut *ctx, calls.clone()).expect("install");

    // Rust-only pending table: submit directly (no JS promise/Map).
    const NR: usize = 100_000;
    let before = rss_bytes();
    let heap_before = heap_bytes(&*ctx, &*rt);
    for i in 0..NR {
        calls.submit("hold", &[json!(i)], 0).expect("submit");
    }
    let after = rss_bytes();
    let heap_after = heap_bytes(&*ctx, &*rt);
    let rust_per = (after.saturating_sub(before)) as f64 / NR as f64;
    assert_eq!(calls.pending_count(), NR);
    {
        let mut h = held.lock().unwrap();
        for call in h.drain(..) {
            call.complete(Value::Null);
        }
    }
    let _ = calls.poll_async_host_calls();
    assert_eq!(calls.pending_count(), 0);

    // JS promise + Map + Rust pending: submit via JS.
    const NJ: usize = 50_000;
    let before_js = rss_bytes();
    let heap_before_js = heap_bytes(&*ctx, &*rt);
    let _ = ctx
        .eval(
            &format!("(function(){{var A={A};for(var i=0;i<{NJ};i++)A.callWithId('hold',[i]);}})()"),
            "mem-js",
        )
        .expect("js submit");
    let after_js = rss_bytes();
    let heap_after_js = heap_bytes(&*ctx, &*rt);
    let js_per = (after_js.saturating_sub(before_js)) as f64 / NJ as f64;
    let js_heap_per = match (heap_before_js, heap_after_js) {
        (Some(a), Some(b)) => (b.saturating_sub(a)) as f64 / NJ as f64,
        _ => -1.0,
    };
    assert_eq!(calls.pending_count(), NJ);
    {
        let mut h = held.lock().unwrap();
        for call in h.drain(..) {
            call.complete(Value::Null);
        }
    }
    let _ = ctx.run_jobs();
    let after_drain = rss_bytes();
    let heap_after_drain = heap_bytes(&*ctx, &*rt);
    assert_eq!(calls.pending_count(), 0);
    assert_eq!(eval_str(&mut *ctx, &format!("{A}.pendingCount()")), "0");

    eprintln!(
        "[W488A] {name} memory/pending: rust_only={rust_per:.0}B (struct {}B) js_promise+map+rust={js_per:.0}B (js_heap={js_heap_per:.0}B, completion struct {}B) rss_before={:.1}MB after_rust={:.1}MB after_js={:.1}MB after_drain={:.1}MB heap_before={:?} after_rust={:?} after_js={:?} after_drain={:?}",
        pending_call_struct_bytes(),
        completion_struct_bytes(),
        before as f64 / 1048576.0,
        after as f64 / 1048576.0,
        after_js as f64 / 1048576.0,
        after_drain as f64 / 1048576.0,
        heap_before,
        heap_after,
        heap_after_js,
        heap_after_drain
    );
}

fn bench_concurrency(name: &str, rt: Arc<dyn JsRuntimeHandle>, n: usize) {
    let mut worlds: Vec<(Box<dyn JsContextHandle>, AsyncHostCalls)> = Vec::new();
    for i in 0..n {
        let mut ctx = rt.new_context().expect("ctx");
        let calls = AsyncHostCalls::new();
        let idx = i as u64;
        calls.register_handler("sleep", move |call, args| {
            let v = args.first().cloned().unwrap_or(json!(idx));
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                call.complete(v);
            });
            Ok(())
        });
        install_async_host_bridge(&mut *ctx, calls.clone()).expect("install");
        worlds.push((ctx, calls));
    }
    let t_submit = Instant::now();
    for (i, (ctx, _)) in worlds.iter_mut().enumerate() {
        let _ = ctx
            .eval(
                &format!("(function(){{var A={A};globalThis.__res=null;A.call('sleep',[{i}]).then(function(v){{globalThis.__res=v;}});}})()"),
                "conc-submit",
            )
            .expect("submit");
    }
    let submit_ms = t_submit.elapsed().as_secs_f64() * 1000.0;
    let t_pump = Instant::now();
    let mut done = vec![false; n];
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && done.iter().any(|d| !d) {
        for (i, (ctx, _)) in worlds.iter_mut().enumerate() {
            if done[i] {
                continue;
            }
            let _ = ctx.run_jobs();
            if eval_str(&mut **ctx, "globalThis.__res") != "null" {
                done[i] = true;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let pump_ms = t_pump.elapsed().as_secs_f64() * 1000.0;
    assert!(done.iter().all(|d| *d), "all resolved");
    for (i, (ctx, _)) in worlds.iter_mut().enumerate() {
        assert_eq!(eval_str(&mut **ctx, "globalThis.__res"), i.to_string());
    }
    let serial_ms = (n as f64) * 50.0;
    eprintln!(
        "[W488A] {name} concurrency: {n} contexts pending async calls submit={submit_ms:.1}ms pump={pump_ms:.1}ms total={:.1}ms (serialized wait would be {serial_ms:.0}ms, speedup {:.1}x)",
        submit_ms + pump_ms,
        serial_ms / (submit_ms + pump_ms)
    );
}

fn main() {
    eprintln!(
        "[W488A] struct sizes: PendingCall={}B AsyncCompletion={}B",
        pending_call_struct_bytes(),
        completion_struct_bytes()
    );
    let mode = std::env::args().nth(1).unwrap_or_default();
    let make_qjs = || -> Arc<dyn JsRuntimeHandle> {
        Arc::from(
            jsrt::backends::quickjs::QuickJsEngine
                .new_runtime(RuntimeOptions::default())
                .expect("quickjs runtime"),
        )
    };
    #[cfg(feature = "backend-jsc")]
    let make_jsc = || -> Arc<dyn JsRuntimeHandle> {
        Arc::from(
            jsrt::backends::jsc::JscEngine::new()
                .expect("JscEngine::new")
                .new_runtime(RuntimeOptions::default())
                .expect("jsc runtime"),
        )
    };
    match mode.as_str() {
        "mem-qjs" => bench_memory("quickjs", make_qjs),
        "mem-jsc" => {
            #[cfg(feature = "backend-jsc")]
            bench_memory("jsc", make_jsc);
        }
        "bench-qjs" => {
            let rt = make_qjs();
            bench_overhead("quickjs", rt.clone());
            bench_concurrency("quickjs", rt, 25);
        }
        "bench-jsc" => {
            #[cfg(feature = "backend-jsc")]
            {
                let rt = make_jsc();
                bench_overhead("jsc", rt.clone());
                bench_concurrency("jsc(shared-group)", rt, 25);
            }
        }
        _ => {
            bench_memory("quickjs", make_qjs);
            let qjs_rt = make_qjs();
            bench_overhead("quickjs", qjs_rt.clone());
            bench_concurrency("quickjs", qjs_rt, 25);
            #[cfg(feature = "backend-jsc")]
            {
                bench_memory("jsc", make_jsc);
                let jsc_rt = make_jsc();
                bench_overhead("jsc", jsc_rt.clone());
                bench_concurrency("jsc(shared-group)", jsc_rt, 25);
            }
        }
    }
}
