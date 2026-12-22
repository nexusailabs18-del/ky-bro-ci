//! KYVELIX-W470A — QuickJS host-call / eval / job-pump micro-profile.
//!
//! Measures the jsrt-owned per-call overhead on the engine-agnostic seam
//! (`JsContextHandle::register_fn`, the path cdp uses) and the public
//! `Context::register_fn` path. Read-only diagnostic; no repo temp files.

use std::time::Instant;

use jsrt::backends::quickjs::{QuickJsEngine, QuickJsRuntime};
use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle};
use jsrt::runtime::Runtime;

fn ns_per(d: std::time::Duration, n: usize) -> f64 {
    d.as_secs_f64() * 1e9 / n as f64
}

fn main() {
    let iters: usize = std::env::var("W470A_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(50_000);

    // ---- engine-agnostic seam path (cdp shape) ----
    let engine = QuickJsEngine;
    let rt = engine.new_runtime(Default::default()).expect("runtime");
    let mut ctx = rt.new_context().expect("context");
    ctx.register_fn(
        "__h0",
        0,
        Box::new(|_c: &mut dyn JsContextHandle, _a: &[Box<dyn jsrt::engine::JsValueHandle>]| Ok(serde_json::Value::Null)),
    )
    .unwrap();
    ctx.register_fn(
        "__h1",
        1,
        Box::new(|_c: &mut dyn JsContextHandle, a: &[Box<dyn jsrt::engine::JsValueHandle>]| {
            let s = a.first().map(|v| v.to_display_string()).unwrap_or_default();
            Ok(serde_json::Value::String(s))
        }),
    )
    .unwrap();
    ctx.register_fn(
        "__h2",
        2,
        Box::new(|_c: &mut dyn JsContextHandle, a: &[Box<dyn jsrt::engine::JsValueHandle>]| {
            let s = a.first().map(|v| v.to_display_string()).unwrap_or_default();
            let n = a.get(1).map(|v| v.to_json().as_i64().unwrap_or(0)).unwrap_or(0);
            Ok(serde_json::json!({"s": s, "n": n}))
        }),
    )
    .unwrap();
    ctx.register_fn(
        "__hobj",
        1,
        Box::new(|_c: &mut dyn JsContextHandle, a: &[Box<dyn jsrt::engine::JsValueHandle>]| {
            let v = a.first().map(|v| v.to_json()).unwrap_or(serde_json::Value::Null);
            Ok(v)
        }),
    )
    .unwrap();

    let cases: [(&str, &str); 4] = [
        ("engine h0 null", &format!("for(let i=0;i<{iters};i++)__h0();")),
        ("engine h1 str", &format!("for(let i=0;i<{iters};i++)__h1('abc');")),
        ("engine h2 obj", &format!("for(let i=0;i<{iters};i++)__h2('abc',42);")),
        ("engine hobj", &format!("for(let i=0;i<{iters};i++)__hobj({{a:1,b:'x'}});")),
    ];
    for (name, src) in cases {
        let t = Instant::now();
        ctx.eval(src, "bench.js").expect("eval");
        let d = t.elapsed();
        println!("{name:18} {:8.1} ns/call  ({} calls, {:.1} ms)", ns_per(d, iters), iters, d.as_secs_f64() * 1e3);
    }

    // eval small script
    let n_eval = 20_000usize;
    let t = Instant::now();
    for _ in 0..n_eval {
        ctx.eval("1+1", "bench.js").expect("eval");
    }
    let d = t.elapsed();
    println!("eval small         {:8.1} ns/eval  ({} evals, {:.1} ms)", ns_per(d, n_eval), n_eval, d.as_secs_f64() * 1e3);

    // eval 40 KB script (compile + run)
    let mut big = String::with_capacity(40_000);
    big.push_str("var __w470a_acc=0;");
    for i in 0..800 {
        big.push_str(&format!("__w470a_acc += {i};"));
    }
    let n_big = 200usize;
    let t = Instant::now();
    for _ in 0..n_big {
        ctx.eval(&big, "big.js").expect("eval big");
    }
    let d = t.elapsed();
    println!("eval 40KB          {:8.1} us/eval  ({} evals, {:.1} ms)", d.as_secs_f64() * 1e6 / n_big as f64, n_big, d.as_secs_f64() * 1e3);

    // run_jobs empty
    let n_jobs = 100_000usize;
    let t = Instant::now();
    for _ in 0..n_jobs {
        let _ = ctx.run_jobs();
    }
    let d = t.elapsed();
    println!("run_jobs empty     {:8.1} ns/call  ({} calls, {:.1} ms)", ns_per(d, n_jobs), n_jobs, d.as_secs_f64() * 1e3);

    // run_jobs with 1 promise job each
    let n_pj = 20_000usize;
    let t = Instant::now();
    for _ in 0..n_pj {
        ctx.eval("Promise.resolve(1).then(()=>{})", "p.js").expect("eval");
        let _ = ctx.run_jobs();
    }
    let d = t.elapsed();
    println!("eval+1job          {:8.1} ns/iter  ({} iters, {:.1} ms)", ns_per(d, n_pj), n_pj, d.as_secs_f64() * 1e3);

    // ---- public Context::register_fn path ----
    let rt2 = Runtime::new().expect("runtime2");
    let mut c2 = rt2.new_context().expect("ctx2");
    c2.register_fn("__p0", 0, Box::new(|_c: &mut jsrt::Context, _a: &[jsrt::JsValue]| Ok(serde_json::Value::Null))).unwrap();
    c2.register_fn(
        "__p1",
        1,
        Box::new(|_c: &mut jsrt::Context, a: &[jsrt::JsValue]| {
            let s = a.first().map(|v| v.to_display_string()).unwrap_or_default();
            Ok(serde_json::Value::String(s))
        }),
    )
    .unwrap();
    for (name, src) in [
        ("public p0 null", format!("for(let i=0;i<{iters};i++)__p0();")),
        ("public p1 str", format!("for(let i=0;i<{iters};i++)__p1('abc');")),
    ] {
        let t = Instant::now();
        c2.eval_value(&src, "bench.js").expect("eval");
        let d = t.elapsed();
        println!("{name:18} {:8.1} ns/call  ({} calls, {:.1} ms)", ns_per(d, iters), iters, d.as_secs_f64() * 1e3);
    }

    // keep QuickJsRuntime import used
    let _ = std::any::type_name::<QuickJsRuntime>();
}
