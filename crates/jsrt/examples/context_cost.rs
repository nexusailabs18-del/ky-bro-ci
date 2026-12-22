//! KYVELIX-W59-P2 — per-context / per-target cost bench (wave 59, perf-js).
//!
//! Measures what one tab's JS world costs in jsrt: runtime creation,
//! context creation, host-fn registration, prelude install (fresh compile
//! per world — the current engine-trait path — vs the process-wide
//! bytecode cache) and a page-like workload. Reports wall time, process
//! RSS and the QuickJS heap (`JS_ComputeMemoryUsage`) per step.
//!
//! Env knobs:
//!   KYVELIX_BENCH_CONTEXTS   number of worlds per phase (default 10)
//!   KYVELIX_BENCH_PRELUDE_KB synthetic prelude size in KB (default 1400,
//!                            the real dom prelude is ~1360 KB)
//!   KYVELIX_BENCH_HOSTFNS    host fns registered per context (default 40,
//!                            mirrors the cdp per-context registration count)
//!   KYVELIX_BENCH_LIMIT      runtime memory limit in bytes; "default" =
//!                            RuntimeOptions::default(), "0" = unlimited
//!                            (what the engine path maps None to today)
//!
//! Run:
//!   cargo run --release -p jsrt --example context_cost
//!   KYVELIX_BENCH_LIMIT=0 cargo run --release -p jsrt --example context_cost

use std::time::Instant;

use jsrt::runtime::{Runtime, RuntimeOptions};
use jsrt::snapshot::{PreludeBytecode, PreludeCache};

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

/// Synthetic prelude of roughly `target_bytes` with the real dom prelude's
/// construct mix (function declarations, classes, object literals, regexes,
/// template strings, try/catch, getters).
fn synthetic_prelude(target_bytes: usize) -> String {
    let mut rng = Lcg::new(0x5EED_1234);
    let mut out = String::with_capacity(target_bytes + 4096);
    out.push_str("(function() {\n'use strict';\n");
    out.push_str("const __kyHost = globalThis.__kyvelix_h0;\n");
    out.push_str("function __kyBase(a, b) { return a + b; }\n");
    out.push_str("const __kyBaseObj = { a: 0, b: 'base', c: [1, 2, 3] };\n");
    out.push_str("class __kyBaseCls { constructor(v) { this.v = v; } get d() { return this.v * 2; } }\n");
    let mut i = 0usize;
    while out.len() < target_bytes {
        let rep = i % 9;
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
                "function __kyFn{i}() {{ const a = [{i}]; a.push(`v${{ {i} }}`); return a.length + '{rep}'; }}\n"
            )),
        }
        i += 1;
    }
    out.push_str("globalThis.__kyDone = true;\n})();\n");
    out
}

/// A small page-like workload: a few thousand live objects (the DOM-parse
/// plateau analogue).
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

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let n = env_usize("KYVELIX_BENCH_CONTEXTS", 10);
    let prelude_kb = env_usize("KYVELIX_BENCH_PRELUDE_KB", 1400);
    let hostfns = env_usize("KYVELIX_BENCH_HOSTFNS", 40) as i32;
    let limit: usize = match std::env::var("KYVELIX_BENCH_LIMIT").as_deref() {
        Ok("0") => 0,
        Ok(s) => s.parse().unwrap_or(RuntimeOptions::default().memory_limit),
        Err(_) => RuntimeOptions::default().memory_limit,
    };
    let opts = RuntimeOptions {
        memory_limit: limit,
        ..RuntimeOptions::default()
    };

    println!("# context_cost: contexts={n} prelude_kb={prelude_kb} hostfns={hostfns} memory_limit={} ({})",
        limit,
        if limit == 0 { "UNLIMITED".to_string() } else { format!("{} MiB", limit / 1024 / 1024) }
    );
    let prelude = synthetic_prelude(prelude_kb * 1024);
    println!("# prelude source: {} bytes", prelude.len());

    // ------------------------------------------------------------------
    // Phase 1 — per-target worlds: one runtime per world (what cdp does
    // per target), prelude FRESH-COMPILED per world (what the engine-trait
    // path `compile_prelude` does today — it bypasses the shared cache).
    // ------------------------------------------------------------------
    println!("# phase1 per-target (runtime+context+hostfns+fresh-compile+install+page), worlds kept alive");
    let rss0 = rss_kib();
    let mut kept: Vec<(Runtime, jsrt::Context)> = Vec::with_capacity(n);
    let mut tot = std::time::Duration::ZERO;
    for i in 0..n {
        let t_all = Instant::now();
        let t = Instant::now();
        let rt = Runtime::with_options(opts.clone()).expect("runtime");
        let t_rt = t.elapsed();
        let t = Instant::now();
        let mut ctx = rt.new_context().expect("context");
        let t_ctx = t.elapsed();
        let t = Instant::now();
        for j in 0..hostfns {
            ctx.register_fn(&format!("__kyvelix_h{j}"), 1, |_c, _a| Ok(serde_json::json!(null)))
                .expect("register_fn");
        }
        let t_host = t.elapsed();
        let t = Instant::now();
        let bc = PreludeBytecode::compile(&mut ctx, &prelude, "dom-prelude.js").expect("compile");
        let t_compile = t.elapsed();
        let t = Instant::now();
        bc.install(&mut ctx).expect("install");
        let t_install = t.elapsed();
        let t = Instant::now();
        let out = ctx.eval_value(PAGE_SCRIPT, "page.js").expect("page");
        let t_page = t.elapsed();
        let total = t_all.elapsed();
        tot += total;
        println!(
            "  target {i}: rt={:.2?} ctx={:.2?} hostfns={:.2?} compile={:.2?} install={:.2?} page={:.2?} total={:.2?} (page->{}) rss=+{}KiB heap={}KiB",
            t_rt, t_ctx, t_host, t_compile, t_install, t_page, total,
            out.to_display_string(),
            rss_kib() - rss0,
            heap_bytes(&rt) / 1024,
        );
        kept.push((rt, ctx));
    }
    println!(
        "# phase1 summary: {} targets, avg {:.2?}/target, total {:.2?}, rss {} -> {} KiB (+{} KiB, {:.1} KiB/target)",
        n,
        tot / n as u32,
        tot,
        rss0,
        rss_kib(),
        rss_kib() - rss0,
        (rss_kib() - rss0) as f64 / n as f64,
    );
    drop(kept);

    // ------------------------------------------------------------------
    // Phase 2 — shared runtime, N contexts, prelude served from the
    // process-wide bytecode cache (compile once, install N times): the
    // fixed path. Runtime here is unlimited so N live worlds cannot trip
    // a per-runtime cap; we are measuring install TIME.
    // ------------------------------------------------------------------
    println!("# phase2 shared-runtime cached-bytecode install (compile once via PreludeCache, install x{n})");
    let rss0 = rss_kib();
    let rt2 = Runtime::with_options(RuntimeOptions {
        memory_limit: 0,
        ..RuntimeOptions::default()
    })
    .expect("runtime2");
    let t = Instant::now();
    let mut compiler = rt2.new_context().expect("compiler ctx");
    let bc = PreludeCache::shared()
        .get_or_compile(&mut compiler, &prelude, "dom-prelude.js")
        .expect("get_or_compile");
    let t_compile_once = t.elapsed();
    println!(
        "  compile-once (cache miss): {:.2?} bytecode={}KiB",
        t_compile_once,
        bc.bytecode_len() / 1024
    );
    let mut kept2: Vec<jsrt::Context> = Vec::with_capacity(n);
    let mut tot_install = std::time::Duration::ZERO;
    let mut tot_ctx = std::time::Duration::ZERO;
    for i in 0..n {
        let t = Instant::now();
        let mut ctx = rt2.new_context().expect("context");
        let t_ctx = t.elapsed();
        for j in 0..hostfns {
            ctx.register_fn(&format!("__kyvelix_h{j}"), 1, |_c, _a| Ok(serde_json::json!(null)))
                .expect("register_fn");
        }
        let t = Instant::now();
        bc.install(&mut ctx).expect("install");
        let t_install = t.elapsed();
        ctx.eval_value(PAGE_SCRIPT, "page.js").expect("page");
        tot_ctx += t_ctx;
        tot_install += t_install;
        println!(
            "  ctx {i}: new_context={:.2?} install(cached)={:.2?} rss=+{}KiB heap={}KiB",
            t_ctx,
            t_install,
            rss_kib() - rss0,
            heap_bytes(&rt2) / 1024,
        );
        kept2.push(ctx);
    }
    println!(
        "# phase2 summary: avg new_context {:.2?}, avg cached install {:.2?}, rss +{} KiB over {} live worlds ({:.1} KiB/world), heap {} KiB",
        tot_ctx / n as u32,
        tot_install / n as u32,
        rss_kib() - rss0,
        n,
        (rss_kib() - rss0) as f64 / n as f64,
        heap_bytes(&rt2) / 1024,
    );
    drop(kept2);
    drop(rt2);
    println!("# done. final rss {} KiB (baseline was {} KiB)", rss_kib(), rss0);
}
