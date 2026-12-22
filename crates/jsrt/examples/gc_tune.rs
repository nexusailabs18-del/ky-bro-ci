//! KYVELIX-W64-GC — GC-tuning micro-bench (round-2 memory agent).
//!
//! Measures the two things the GC knobs trade against each other, in-process
//! (no engine boot, no CDP): per-world install cost + RSS/heap after N
//! worlds, and raw eval speed on allocation-heavy workloads.
//!
//! Phases:
//!   A. install — R repetitions of (runtime + context + cached-bytecode
//!      prelude install + page script), everything dropped between reps, so
//!      `KYVELIX_GC_ON_DROP` and the GC threshold are both exercised.
//!   B. churn   — object churn / string concat / property churn on one
//!      long-lived world (the GC-threshold-sensitive workloads).
//!
//! Env knobs:
//!   KYVELIX_GC_BENCH_REPS   install repetitions (default 5)
//!   KYVELIX_GC_BENCH_KB     synthetic prelude size in KB (default 1400)
//!
//! Run:
//!   cargo run --release -p jsrt --example gc_tune
//!   KYVELIX_GC_THRESHOLD=262144 cargo run --release -p jsrt --example gc_tune

use std::time::Instant;

use jsrt::runtime::{Runtime, RuntimeOptions};
use jsrt::snapshot::PreludeCache;

/// Process RSS in KiB from /proc/self/status (VmRSS).
fn rss_kib() -> u64 {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: String = rest
                .trim()
                .trim_end_matches("kB")
                .trim()
                .chars()
                .filter(|c| c.is_ascii_digit())
                .collect();
            return kb.parse().unwrap_or(0);
        }
    }
    0
}

/// QuickJS heap bytes currently allocated on `rt` (`malloc_size`).
fn heap_bytes(rt: &Runtime) -> i64 {
    let mut usage = jsrt::ffi::JSMemoryUsage::default();
    // SAFETY: `rt` is live and `usage` is a valid out-pointer.
    unsafe { jsrt::ffi::JS_ComputeMemoryUsage(rt.raw_rt(), &mut usage) };
    usage.malloc_size
}

/// Deterministic PRNG (no dependency; stable output across runs).
struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next_u32(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }
    fn below(&mut self, n: u32) -> u32 {
        self.next_u32() % n
    }
}

/// Synthetic prelude with the dom prelude's construct mix (same generator as
/// `context_cost`, so the two benches are comparable).
fn synthetic_prelude(target_bytes: usize) -> String {
    let mut rng = Lcg::new(0x5EED_1234);
    let mut out = String::with_capacity(target_bytes + 4096);
    out.push_str("(function() {\n'use strict';\n");
    out.push_str("function __kyBase(a, b) { return a + b; }\n");
    let mut i = 0usize;
    while out.len() < target_bytes {
        match rng.below(6) {
            0 => out.push_str(&format!(
                "function __kyFn{i}(a, b) {{ let s = 0; for (let j = 0; j < 10; j++) {{ s += a * j + b; }} if (s > 100) {{ try {{ s /= 2; }} catch (e) {{ s = 0; }} }} return s; }}\n"
            )),
            1 => out.push_str(&format!(
                "class __kyCls{i} {{ constructor() {{ this.p{i} = '{i}'; }} method{i}() {{ return this.p{i} + __kyBase(1, 2); }} get g{i}() {{ return {i}; }} }}\n"
            )),
            2 => out.push_str(&format!(
                "const __kyObj{i} = {{ a{i}: {i}, b{i}: '__kyLit{i}', c{i}: [{i}, {i} + 1], re{i}: /ab(c){i}/g, t{i}: `tpl ${{ {i} }} end` }};\n"
            )),
            3 => out.push_str(&format!(
                "function __kyFn{i}(o) {{ return o && o['__kyAttr{i}'] && o.__kyMethod{i}('__kyArg{i}') && \"__kyStr{i}\"; }}\n"
            )),
            4 => out.push_str(&format!(
                "globalThis.__kyG{i} = function(x) {{ try {{ return x ?? {i}; }} finally {{ }} }};\n"
            )),
            _ => out.push_str(&format!(
                "function __kyFn{i}() {{ const a = [{i}]; a.push(`v${{ {i} }}`); return a.length; }}\n"
            )),
        }
        i += 1;
    }
    out.push_str("globalThis.__kyDone = true;\n})();\n");
    out
}

/// A small page-like workload: a few thousand live objects.
const PAGE_SCRIPT: &str = r#"
(function(){
  const arr = [];
  for (let i = 0; i < 2000; i++) {
    arr.push({ idx: i, name: 'node-' + i, cls: 'c' + (i % 7), fn: function(){ return i; } });
  }
  globalThis.__page = arr;
  return arr.length;
})();
"#;

/// Allocation-heavy eval workloads (the GC-threshold-sensitive set).
const CHURN: &[(&str, &str)] = &[
    ("object-churn", "var a=[]; for (let i=0;i<2e6;i++) a.push({x:i,y:'s'+i}); a.length"),
    ("string-concat", "var s=''; for (let i=0;i<2e5;i++) s+=i; s.length"),
    ("property-churn", "var o={}; for (let i=0;i<1e6;i++) o['k'+i]=i; Object.keys(o).length"),
];

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Runtime memory limit for the bench: `KYVELIX_GC_BENCH_LIMIT` (bytes;
/// `0` = unlimited, unset = `RuntimeOptions::default()`).
fn bench_limit() -> usize {
    match std::env::var("KYVELIX_GC_BENCH_LIMIT").as_deref() {
        Ok("0") => 0,
        Ok(s) => s.parse().unwrap_or(RuntimeOptions::default().memory_limit),
        Err(_) => RuntimeOptions::default().memory_limit,
    }
}

fn min(v: &[f64]) -> f64 {
    v.iter().copied().fold(f64::INFINITY, f64::min)
}

fn median(v: &[f64]) -> f64 {
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    s[s.len() / 2]
}

fn main() {
    let reps = env_usize("KYVELIX_GC_BENCH_REPS", 5);
    let prelude_kb = env_usize("KYVELIX_GC_BENCH_KB", 1400);
    let opts = RuntimeOptions {
        memory_limit: bench_limit(),
        ..RuntimeOptions::default()
    };
    println!(
        "# gc_tune: reps={reps} prelude_kb={prelude_kb} memory_limit={} gc_threshold={} gc_on_drop={}",
        opts.memory_limit,
        jsrt::Runtime::new().map(|rt| rt.gc_threshold()).unwrap_or(0),
        jsrt::gc::run_gc_on_drop(),
    );
    let prelude = synthetic_prelude(prelude_kb * 1024);

    // ------------------------------------------------------------------
    // Phase A — per-world install cost + retained memory. One runtime per
    // rep (what cdp does per target); the bytecode is compiled ONCE and
    // shared (the PreludeCache path), so only install is measured.
    // ------------------------------------------------------------------
    let seed_rt = Runtime::with_options(opts.clone()).expect("seed runtime");
    let mut seed_ctx = seed_rt.new_context().expect("seed ctx");
    let bytecode = PreludeCache::shared()
        .get_or_compile(&mut seed_ctx, &prelude, "dom-prelude.js")
        .expect("compile prelude");
    drop(seed_ctx);
    drop(seed_rt);

    let rss0 = rss_kib();
    let mut install_ms: Vec<f64> = Vec::with_capacity(reps);
    let mut world_rss: Vec<u64> = Vec::with_capacity(reps);
    let mut world_heap: Vec<i64> = Vec::with_capacity(reps);
    for rep in 0..reps {
        let rt = Runtime::with_options(opts.clone()).expect("runtime");
        let mut ctx = rt.new_context().expect("context");
        let t = Instant::now();
        bytecode.install(&mut ctx).expect("install");
        let install = t.elapsed().as_secs_f64() * 1000.0;
        let out = ctx.eval_value(PAGE_SCRIPT, "page.js").expect("page");
        assert_eq!(out.to_display_string(), "2000");
        world_rss.push(rss_kib());
        world_heap.push(heap_bytes(&rt) / 1024);
        install_ms.push(install);
        drop(ctx);
        drop(rt);
        println!(
            "  rep {rep}: install={install:.2}ms rss={} KiB heap={} KiB",
            world_rss[rep],
            world_heap[rep]
        );
    }
    println!(
        "# phaseA install: min={:.2}ms median={:.2}ms | world rss median={} KiB heap median={} KiB | process rss {} -> {} KiB",
        min(&install_ms),
        median(&install_ms),
        median(&world_rss.iter().map(|v| *v as f64).collect::<Vec<_>>()),
        median(&world_heap.iter().map(|v| *v as f64).collect::<Vec<_>>()),
        rss0,
        rss_kib(),
    );

    // ------------------------------------------------------------------
    // Phase B — eval speed on allocation-heavy workloads (one world).
    // ------------------------------------------------------------------
    let rt = Runtime::with_options(opts.clone()).expect("churn runtime");
    let mut ctx = rt.new_context().expect("churn ctx");
    for (label, expr) in CHURN {
        let mut samples: Vec<f64> = Vec::new();
        for _ in 0..3 {
            let t = Instant::now();
            let out = ctx.eval_value(expr, "churn.js").expect("churn eval");
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            assert!(!out.to_display_string().is_empty());
            samples.push(ms);
        }
        println!(
            "# phaseB {label}: min={:.1}ms median={:.1}ms (heap {} KiB)",
            min(&samples),
            median(&samples),
            heap_bytes(&rt) / 1024,
        );
    }
    drop(ctx);
    drop(rt);
    println!("# done. final rss {} KiB (baseline {} KiB)", rss_kib(), rss0);
}