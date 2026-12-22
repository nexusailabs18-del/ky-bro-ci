//! KYVELIX-W474A — fp prelude memory + startup profiler (fp-owned).
//!
//! Measures generated source size, QuickJS bytecode size, compile/install
//! time, per-world heap breakdown (JS_ComputeMemoryUsage), per-unit lazy
//! install costs, eager vs lazy, 20-world marginal heap, and JSC heap/RSS.
//!
//! Run: cargo run -p fp --features probe-engine,backend-jsc --example w474a_profile --release

use fp::persona::{Persona, PersonaProfile};
use fp::prelude::{fingerprint_prelude, PRELUDE_UNITS};
use std::time::Instant;

fn rss_kb() -> u64 {
    let s = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages: u64 = s.split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or(0);
    pages * 4
}

fn main() {
    let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0xDEAD_BEEF_1234_5678);
    let t0 = Instant::now();
    let src = match std::env::var("W474A_PRELUDE_FILE") {
        Ok(p) => std::fs::read_to_string(p).expect("prelude file"),
        Err(_) => fingerprint_prelude(&persona),
    };
    let gen_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!("== fp prelude baseline ==");
    println!("persona={} source_bytes={} gen_ms={:.3}", persona.id, src.len(), gen_ms);

    // ---------------- QuickJS ----------------
    {
        use jsrt::backends::quickjs::{QuickJsEngine, QuickJsRuntime};
        use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle};
        use jsrt::Runtime;

        let rt = Runtime::new().expect("qjs runtime");
        let qrt = QuickJsRuntime::from_runtime(rt);
        let mut ctx = qrt.new_context().expect("qjs context");
        let engine = QuickJsEngine;

        let m0 = qrt.used_memory();
        let t = Instant::now();
        let bc = engine
            .compile_prelude(&mut *ctx, &src, "fp-prelude.js")
            .expect("qjs bytecode");
        let compile_ms = t.elapsed().as_secs_f64() * 1000.0;
        let bc_len = bc.bytecode_len();
        let m1 = qrt.used_memory();

        let t = Instant::now();
        let mode = engine
            .install_prelude(&mut *ctx, bc.as_ref(), &src)
            .expect("qjs install");
        let install_ms = t.elapsed().as_secs_f64() * 1000.0;
        let m2 = qrt.used_memory();

        println!("\n== QuickJS (1 world) ==");
        println!("bytecode_bytes={} compile_ms={:.3} install_ms={:.3} mode={:?}", bc_len, compile_ms, install_ms, mode);
        println!(
            "heap before: malloc={} count={} str={}/{} obj={}/{} func={}/{} code={} atom={}/{} prop={}/{} shape={}/{}",
            m0.malloc_size, m0.malloc_count, m0.str_count, m0.str_size, m0.obj_count, m0.obj_size,
            m0.js_func_count, m0.js_func_size, m0.js_func_code_size, m0.atom_count, m0.atom_size,
            m0.prop_count, m0.prop_size, m0.shape_count, m0.shape_size
        );
        println!(
            "heap after compile: malloc={} count={} str={}/{} obj={}/{} func={}/{} code={} atom={}/{}",
            m1.malloc_size, m1.malloc_count, m1.str_count, m1.str_size, m1.obj_count, m1.obj_size,
            m1.js_func_count, m1.js_func_size, m1.js_func_code_size, m1.atom_count, m1.atom_size
        );
        println!(
            "heap after install: malloc={} count={} str={}/{} obj={}/{} func={}/{} code={} atom={}/{} prop={}/{} shape={}/{}",
            m2.malloc_size, m2.malloc_count, m2.str_count, m2.str_size, m2.obj_count, m2.obj_size,
            m2.js_func_count, m2.js_func_size, m2.js_func_code_size, m2.atom_count, m2.atom_size,
            m2.prop_count, m2.prop_size, m2.shape_count, m2.shape_size
        );
        println!(
            "delta install: malloc={} str={} obj={} func={} code={} atom={} prop={} shape={}",
            m2.malloc_size - m1.malloc_size, m2.str_size - m1.str_size, m2.obj_size - m1.obj_size,
            m2.js_func_size - m1.js_func_size, m2.js_func_code_size - m1.js_func_code_size,
            m2.atom_size - m1.atom_size, m2.prop_size - m1.prop_size, m2.shape_size - m1.shape_size
        );

        // Per-unit lazy install costs (sequential in the same world).
        println!("\n-- per-unit lazy install (QuickJS, sequential) --");
        let mut prev = qrt.used_memory();
        for unit in PRELUDE_UNITS {
            let code = format!(
                "globalThis[Symbol.for('kyvelix.internal')].__kyvelix_fp_activate('{}'); 'ok'",
                unit
            );
            let t = Instant::now();
            let r = ctx.eval_and_run_jobs(&code, "w474a-unit.js");
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            let cur = qrt.used_memory();
            let ok = r.is_ok();
            println!(
                "unit={:<14} ok={} ms={:.3} d_malloc={} d_str={} d_obj={} d_func={} d_code={}",
                unit, ok, ms, cur.malloc_size - prev.malloc_size, cur.str_size - prev.str_size,
                cur.obj_size - prev.obj_size, cur.js_func_size - prev.js_func_size,
                cur.js_func_code_size - prev.js_func_code_size
            );
            prev = cur;
        }
        let m3 = qrt.used_memory();
        println!(
            "after all units: malloc={} (delta from post-install {}) str={} obj={} func={} code={}",
            m3.malloc_size, m3.malloc_size - m2.malloc_size, m3.str_size, m3.obj_size,
            m3.js_func_count, m3.js_func_code_size
        );

        // Eager mode in a fresh world.
        let rt2 = Runtime::new().expect("qjs runtime2");
        let qrt2 = QuickJsRuntime::from_runtime(rt2);
        let mut ctx2 = qrt2.new_context().expect("qjs ctx2");
        let _ = ctx2.eval_and_run_jobs("globalThis.__kyvelix_fp_eager = true; 'ok'", "eager.js");
        let e0 = qrt2.used_memory();
        let t = Instant::now();
        let _ = engine.install_prelude(&mut *ctx2, bc.as_ref(), &src).expect("eager install");
        let eager_ms = t.elapsed().as_secs_f64() * 1000.0;
        let e1 = qrt2.used_memory();
        println!(
            "\n-- eager world -- install_ms={:.3} d_malloc={} d_str={} d_obj={} d_func={} d_code={}",
            eager_ms, e1.malloc_size - e0.malloc_size, e1.str_size - e0.str_size,
            e1.obj_size - e0.obj_size, e1.js_func_size - e0.js_func_size,
            e1.js_func_code_size - e0.js_func_code_size
        );

        // Function-instantiation probe: does QuickJS create nested closures eagerly?
        {
            let rt4 = Runtime::new().expect("qjs runtime4");
            let qrt4 = QuickJsRuntime::from_runtime(rt4);
            let mut c = qrt4.new_context().expect("ctx4");
            let f0 = qrt4.used_memory().js_func_count;
            let _ = c.eval_and_run_jobs("(function(){ function a(){} function b(){ function c(){} function d(){ function e(){} } } })()", "f1.js");
            let f1 = qrt4.used_memory().js_func_count;
            let _ = c.eval_and_run_jobs("(function(){ function a(){} function b(){ function c(){} function d(){ function e(){} } } })", "f2.js");
            let f2 = qrt4.used_memory().js_func_count;
            let _ = c.eval_and_run_jobs("globalThis.__g = function(){ function inner(){} function inner2(){} }; 'ok'", "f3.js");
            let f3 = qrt4.used_memory().js_func_count;
            let _ = c.eval_and_run_jobs("globalThis.__g(); 'ok'", "f4.js");
            let f4 = qrt4.used_memory().js_func_count;
            println!("\n-- func probe -- base={} after_call={} after_def_only={} after_keep_outer={} after_call_outer={}", f0, f1, f2, f3, f4);
        }

        // 20-world marginal heap (same runtime, cached bytecode).
        let rt3 = Runtime::new().expect("qjs runtime3");
        let qrt3 = QuickJsRuntime::from_runtime(rt3);
        let w0 = qrt3.used_memory().malloc_size;
        let rss_w0 = rss_kb();
        let mut ctxs = Vec::new();
        let t = Instant::now();
        for _ in 0..20 {
            let mut c = qrt3.new_context().expect("ctx");
            let _ = engine.install_prelude(&mut *c, bc.as_ref(), &src).expect("install");
            ctxs.push(c);
        }
        let twenty_ms = t.elapsed().as_secs_f64() * 1000.0;
        let w20 = qrt3.used_memory().malloc_size;
        let rss_w20 = rss_kb();
        println!(
            "\n-- 20 worlds (QuickJS, same runtime) -- total_ms={:.1} per_world_ms={:.2} heap_delta={} per_world_heap={} rss_delta_kb={} per_world_rss_kb={}",
            twenty_ms, twenty_ms / 20.0, w20 - w0, (w20 - w0) / 20,
            rss_w20.saturating_sub(rss_w0), (rss_w20.saturating_sub(rss_w0)) / 20
        );
        drop(ctxs);
    }

    // ---------------- JSC ----------------
    #[cfg(feature = "backend-jsc")]
    {
        use jsrt::backends::jsc::{JscRuntime};
        use jsrt::engine::JsContextHandle;

        let _engine = jsrt::backends::jsc::JscEngine::new().expect("jsc engine");
        let rt = JscRuntime::new();
        let mut ctx = rt.new_context_concrete().expect("jsc ctx");
        let rss0 = rss_kb();
        let h0 = ctx.heap_stats();
        let t = Instant::now();
        let _ = ctx.eval_and_run_jobs(&src, "fp-prelude.js").expect("jsc eval");
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        let h1 = ctx.heap_stats();
        let rss1 = rss_kb();
        println!("\n== JSC (1 world) ==");
        println!("eval_ms={:.3} fp_rss_delta_kb={}", ms, rss1.saturating_sub(rss0));
        if let (Some(a), Some(b)) = (h0, h1) {
            println!(
                "heap before: size={} cap={} extra={} objs={}",
                a.heap_size, a.heap_capacity, a.extra_memory_size, a.object_count
            );
            println!(
                "heap after:  size={} cap={} extra={} objs={} d_size={} d_extra={} d_objs={}",
                b.heap_size, b.heap_capacity, b.extra_memory_size, b.object_count,
                b.heap_size.saturating_sub(a.heap_size),
                b.extra_memory_size.saturating_sub(a.extra_memory_size),
                b.object_count.saturating_sub(a.object_count)
            );
        }
        let types = ctx.heap_type_counts();
        let mut top: Vec<_> = types.into_iter().collect();
        top.sort_by(|a, b| b.1.cmp(&a.1));
        let s: Vec<String> = top.iter().take(8).map(|(k, v)| format!("{}={}", k, v)).collect();
        println!("top types: {}", s.join(" "));

        // 20 JSC worlds marginal RSS.
        let rss_a = rss_kb();
        let mut ctxs = Vec::new();
        let t = Instant::now();
        for _ in 0..20 {
            let mut c = rt.new_context_concrete().expect("jsc ctx");
            let _ = c.eval_and_run_jobs(&src, "fp-prelude.js").expect("jsc eval");
            ctxs.push(c);
        }
        let twenty_ms = t.elapsed().as_secs_f64() * 1000.0;
        let rss_b = rss_kb();
        println!(
            "-- 20 worlds (JSC) -- total_ms={:.1} per_world_ms={:.2} rss_delta_kb={} per_world_kb={}",
            twenty_ms, twenty_ms / 20.0, rss_b.saturating_sub(rss_a), (rss_b.saturating_sub(rss_a)) / 20
        );
        drop(ctxs);
    }
}
