//! KYVELIX-W495A — QuickJS compile/execute/GC-walk micro-profile.
//!
//! Read-only diagnostic for the scripted/replay per-job CPU work owned by
//! jsrt: how much of a 46 KB load-document eval is parse+compile vs execute,
//! how much a 40 KB page script costs, what `JS_ComputeMemoryUsage` costs on
//! a large heap (the adaptive-GC decision path), and large-string host-call
//! conversion. No repo temp files.

use std::time::Instant;

use jsrt::ffi;
use jsrt::runtime::Runtime;

fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn main() {
    let rt = Runtime::new().expect("runtime");
    let mut ctx = rt.new_context().expect("ctx");
    ctx.register_fn(
        "__h",
        1,
        Box::new(|_c: &mut jsrt::Context, a: &[jsrt::JsValue]| {
            let s = a.first().map(|v| v.to_display_string()).unwrap_or_default();
            Ok(serde_json::Value::String(s))
        }),
    )
    .unwrap();

    // 46 KB load-document-shaped source: a big string literal passed to a host fn.
    let html = "x".repeat(45_877);
    let load_src = format!(
        "try {{ __h({:?}); 'ok' }} catch (e) {{ throw e; }}",
        html
    );
    // 40 KB page-script-shaped source: a padded IIFE.
    let mut app_src = String::from("(function(){var a=0;");
    while app_src.len() < 40_000 {
        app_src.push_str("a+=1;");
    }
    app_src.push_str("return a;})();");

    let n = 20usize;
    // 1) plain eval (compile + execute)
    let t = Instant::now();
    for _ in 0..n {
        ctx.eval_value(&load_src, "load-document").expect("eval");
    }
    let load_eval = ms(t.elapsed()) / n as f64;

    // 2) compile+serialize (compile_bytecode = COMPILE_ONLY + JS_WriteObject)
    let t = Instant::now();
    for _ in 0..n {
        let _ = ctx.compile_bytecode(&load_src, "load-document").expect("compile");
    }
    let load_compile = ms(t.elapsed()) / n as f64;

    // 3) cached eval: first call compiles+serializes+executes, later calls
    //    deserialize+execute.
    let t = Instant::now();
    ctx.eval_value_cached(&load_src, "load-document").expect("cached1");
    let load_cached_first = ms(t.elapsed());
    let t = Instant::now();
    for _ in 0..n {
        ctx.eval_value_cached(&load_src, "load-document").expect("cached");
    }
    let load_cached_hit = ms(t.elapsed()) / n as f64;

    // 4) 40 KB app script: plain eval vs compile-only vs cached hit
    let t = Instant::now();
    for _ in 0..n {
        ctx.eval_value(&app_src, "app.js").expect("app");
    }
    let app_eval = ms(t.elapsed()) / n as f64;
    let t = Instant::now();
    for _ in 0..n {
        let _ = ctx.compile_bytecode(&app_src, "app.js").expect("compile app");
    }
    let app_compile = ms(t.elapsed()) / n as f64;
    let t = Instant::now();
    ctx.eval_value_cached(&app_src, "app.js").expect("appc1");
    let app_cached_first = ms(t.elapsed());
    let t = Instant::now();
    for _ in 0..n {
        ctx.eval_value_cached(&app_src, "app.js").expect("appc");
    }
    let app_cached_hit = ms(t.elapsed()) / n as f64;

    // 5) JS_ComputeMemoryUsage cost on a large heap (adaptive-GC decision).
    ctx.eval_value(
        "(function(){var a=[];for(var i=0;i<200000;i++)a.push({i:i,s:'x'+i});globalThis.__keep=a;})()",
        "fill.js",
    )
    .expect("fill");
    let t = Instant::now();
    for _ in 0..20 {
        let mut u = ffi::JSMemoryUsage::default();
        unsafe { ffi::JS_ComputeMemoryUsage(rt.raw_rt(), &mut u) };
    }
    let memusage = ms(t.elapsed()) / 20.0;
    let mut u = ffi::JSMemoryUsage::default();
    unsafe { ffi::JS_ComputeMemoryUsage(rt.raw_rt(), &mut u) };
    let heap_mb = u.malloc_size as f64 / (1024.0 * 1024.0);

    // 6) large-string host-call conversion (40 KB arg)
    let big = "y".repeat(40_000);
    let call_src = format!("for(var i=0;i<200;i++)__h({:?});", big);
    let t = Instant::now();
    ctx.eval_value(&call_src, "hostbig.js").expect("hostbig");
    let host_big = ms(t.elapsed()) / 200.0;

    println!("load-document 46KB: eval={load_eval:.3}ms compile={load_compile:.3}ms cached_first={load_cached_first:.3}ms cached_hit={load_cached_hit:.3}ms");
    println!("app.js 40KB:        eval={app_eval:.3}ms compile={app_compile:.3}ms cached_first={app_cached_first:.3}ms cached_hit={app_cached_hit:.3}ms");
    println!("JS_ComputeMemoryUsage: {memusage:.3}ms on heap {heap_mb:.1}MB");
    println!("host call 40KB string: {host_big:.3}ms/call");
}
