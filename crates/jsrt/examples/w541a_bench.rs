//! KYVELIX-W541A — before/after measurements for W539A jsrt findings:
//! prelude bytecode memory cache retention, selector origin map growth,
//! and wasm module/instance retention across context lifetimes.
//! Temp files only under /tmp/opencode; no repo temp files.

use std::sync::Arc;
use std::time::Instant;

use jsrt::selector::{BackendSelector, SelectorConfig};
use jsrt::snapshot::{PreludeBytecode, PreludeCache};
use jsrt::Runtime;

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

fn bench_prelude_cache() {
    let dir = std::path::PathBuf::from(format!("/tmp/opencode/w541a-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cache = PreludeCache::with_disk_dir(Some(dir.clone()));
    let rt = Runtime::new().expect("rt");
    let mut ctx = rt.new_context().expect("ctx");
    // ~200 KiB string literal per prelude, 60 distinct preludes => ~12 MiB if unbounded.
    let n = 60usize;
    let pad = "a".repeat(200_000);
    let t = Instant::now();
    let mut last_src = String::new();
    for i in 0..n {
        let src = format!("/*w541a-{i}*/ globalThis.__w541a_p = {i}; globalThis.__w541a_s = \"{pad}\";");
        let blob = PreludeBytecode::compile(&mut ctx, &src, &format!("prelude-{i}.js"))
            .expect("compile prelude");
        cache.insert(Arc::new(blob));
        last_src = src;
    }
    let compile_ms = t.elapsed().as_secs_f64() * 1000.0;
    let stats = cache.stats();
    // Hit-rate probe: 100 lookups of the most recent prelude (should all hit).
    let t = Instant::now();
    let mut hits = 0usize;
    for _ in 0..100 {
        if cache.lookup(&last_src).is_some() {
            hits += 1;
        }
    }
    let lookup_us = t.elapsed().as_micros() as f64 / 100.0;
    let after = cache.stats();
    println!(
        "PRELUDE_cache inserted={n} entries={} bytes={} compile_ms={compile_ms:.1} probe_hits={hits}/100 mem_hits={} lookup_us={lookup_us:.2}",
        stats.entries,
        stats.bytes,
        after.memory_hits - stats.memory_hits,
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn bench_selector_origins() {
    let sel = BackendSelector::new(SelectorConfig::default()).expect("selector");
    let n = 2000usize;
    let t = Instant::now();
    for i in 0..n {
        let origin = format!("o{i}.example.test");
        let url = format!("https://{origin}/page");
        let _ = sel.select(&origin, &url);
    }
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    println!(
        "SELECTOR_origins inserted={n} retained={} select_ms={ms:.1}",
        sel.all_selections().len()
    );
}

#[cfg(feature = "wasm-wasmtime")]
fn bench_wasm_context_cycles() {
    use jsrt::engine::JsEngine;
    use jsrt::wasm::global_host;

    let engine = jsrt::backends::quickjs::QuickJsEngine;
    let wat = r#"(module
        (memory (export "mem") 4)
        (func (export "add") (param i32 i32) (result i32) local.get 0 local.get 1 i32.add)
    )"#;
    let wat_js = serde_json::to_string(wat).unwrap();
    let host = global_host();
    let rss0 = rss_kb();
    let cycles = 600usize;
    let t = Instant::now();
    let mut rss_mid = 0u64;
    for i in 0..cycles {
        let rt = engine
            .new_runtime(jsrt::RuntimeOptions {
                enable_wasm: true,
                ..Default::default()
            })
            .expect("rt");
        let mut ctx = rt.new_context().expect("ctx");
        host.install_host_fns(&mut *ctx).expect("install");
        {
            let out = ctx
                .eval(
                    &format!(
                        r#"(() => {{
                            const mid = __kyvWasmCompile({wat_js});
                            const iid = __kyvWasmInstantiate(mid, {{}});
                            return __kyvWasmCall(iid, 'add', [1, 2])[0];
                        }})()"#
                    ),
                    "w541a_wasm.js",
                )
                .expect("eval wasm");
            assert_eq!(out.to_json(), serde_json::json!(3));
        }
        drop(ctx);
        drop(rt);
        if i == cycles / 2 - 1 {
            rss_mid = rss_kb();
        }
    }
    let rss1 = rss_kb();
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    let st = host.stats();
    println!(
        "WASM_cycles cycles={cycles} rss_start_kb={rss0} rss_mid_kb={rss_mid} rss_end_kb={rss1} delta_mid_kb={} delta_full_kb={} ms={ms:.1} modules_after={} instances_after={}",
        rss_mid as i64 - rss0 as i64,
        rss1 as i64 - rss0 as i64,
        st.modules,
        st.instances,
    );
}

fn main() {
    bench_prelude_cache();
    bench_selector_origins();
    #[cfg(feature = "wasm-wasmtime")]
    bench_wasm_context_cycles();
}
