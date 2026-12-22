//! KYVELIX-W275A — per-context (per-tab) JS heap measurement harness.
//!
//! Measures `Runtime::used_memory()` across the exact per-tab world
//! lifecycle the engine performs, so the 100-tab soak number
//! (M11 gate: 100 tabs ≤ 2 GB RSS; W275A target < ~15 MB/tab) can be
//! tracked deterministically instead of through process-RSS noise.
//!
//! The lifecycle mirrors `backends::quickjs::QuickJsEngine`:
//!   * runtime: unlimited memory limit + `set_prop_source_loc(true)`
//!     (the engine-path default),
//!   * `new_context` — auto-installs the W82C engine shims,
//!   * ~40 host-fn registrations (the cdp per-context count),
//!   * dom-prelude install through the process-wide bytecode cache,
//!   * a 20k-node page workload.
//!
//! Three phases:
//!   * **breakdown** — one fresh world, heap delta after each step plus the
//!     `JS_ComputeMemoryUsage` field split (atoms/strings/objects/shapes/
//!     function-code). This is *where* the per-tab bytes live.
//!   * **cycles** — 50 create/install/page/drop cycles on one long-lived
//!     runtime: per-world peak heap and the post-loop heap vs baseline
//!     (leak check).
//!   * **alive** — N worlds held live at once on one runtime: aggregate
//!     heap and the derived per-tab cost (the real soak shape).
//!
//! Env knobs:
//!   KYVELIX_W275A_CONTEXTS  worlds for the alive phase (default 50)
//!   KYVELIX_W275A_PRELUDE_KB  synthetic prelude size in KB (default 3809,
//!                            the real dom prelude is ~3.8 MB)
//!   KYVELIX_W275A_NODES     page node count (default 20000)
//!
//! Run:
//!   cargo run --release -p jsrt --example w275a_ctx_mem

use std::time::Instant;

use jsrt::runtime::{MemoryUsage, Runtime, RuntimeOptions};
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

fn kib(bytes: i64) -> f64 {
    bytes as f64 / 1024.0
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
/// template strings, try/catch, getters). Mirrors `context_cost.rs`.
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

/// A 20k-node DOM-like page: a forest of plain objects, each with children,
/// attributes, a style bag and a listener closure — the JS-heap analogue of
/// a parsed page.
fn page_script(nodes: usize) -> String {
    let per_tree = nodes / 20;
    format!(
        r#"(function () {{
    function makeNode(i) {{
        return {{
            nodeType: 1, id: 'n' + i, className: 'c' + (i % 13),
            children: [], attrs: {{ 'data-i': i }},
            style: {{ color: 'red', display: 'block' }},
            listener: function () {{ return i; }}
        }};
    }}
    const roots = [];
    for (let r = 0; r < 20; r++) {{
        const root = makeNode(r);
        let cur = root;
        for (let i = 1; i < {per_tree}; i++) {{
            const child = makeNode(i);
            cur.children.push(child);
            cur = child;
        }}
        roots.push(root);
    }}
    globalThis.__page = roots;
    return {nodes};
}})()
"#
    )
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Engine-path runtime: unlimited memory + property source locations (what
/// `QuickJsEngine::new_runtime` builds).
fn engine_runtime() -> Runtime {
    let rt = Runtime::with_options(RuntimeOptions {
        memory_limit: 0, // engine_default_memory_limit() with no env override
        ..RuntimeOptions::default()
    })
    .expect("runtime");
    rt.set_prop_source_loc(true);
    rt
}

fn register_hostfns(ctx: &mut jsrt::Context, n: i32) {
    for j in 0..n {
        ctx.register_fn(&format!("__kyvelix_h{j}"), 1, |_c, _a| Ok(serde_json::json!(null)))
            .expect("register_fn");
    }
}

/// Print the interesting `JS_ComputeMemoryUsage` field split.
fn print_usage(tag: &str, u: &MemoryUsage) {
    println!(
        "      {tag}: heap={:.1}KiB atoms={:.1}KiB({}) str={:.1}KiB({}) obj={:.1}KiB({}) shape={:.1}KiB({}) funcode={:.1}KiB({})",
        kib(u.malloc_size),
        kib(u.atom_size), u.atom_count,
        kib(u.str_size), u.str_count,
        kib(u.obj_size), u.obj_count,
        kib(u.shape_size), u.shape_count,
        kib(u.js_func_code_size), u.js_func_count,
    );
}

fn main() {
    let contexts = env_usize("KYVELIX_W275A_CONTEXTS", 50);
    let prelude_kb = env_usize("KYVELIX_W275A_PRELUDE_KB", 3809);
    let nodes = env_usize("KYVELIX_W275A_NODES", 20000);
    let hostfns = 40;

    println!("# KYVELIX-W275A per-context memory: alive_contexts={contexts} prelude_kb={prelude_kb} nodes={nodes} hostfns={hostfns}");
    let prelude = synthetic_prelude(prelude_kb * 1024);
    let page = page_script(nodes);
    println!("# prelude source {} bytes, page {} nodes", prelude.len(), nodes);

    // ------------------------------------------------------------------
    // Phase 1 — single-world breakdown on a fresh runtime (one tab).
    // ------------------------------------------------------------------
    println!("# phase1 breakdown: one fresh world (runtime+ctx+hostfns+prelude+page)");
    {
        let rt = engine_runtime();
        let base = rt.used_memory();
        print_usage("baseline (runtime)", &base);

        let mut ctx = rt.new_context().expect("context");
        let after_ctx = rt.used_memory();
        print_usage("+new_context (intrinsics+W82C shims)", &after_ctx);

        register_hostfns(&mut ctx, hostfns);
        let after_host = rt.used_memory();
        print_usage("+host fns", &after_host);

        // Compile once through the process-wide cache (what the engine path
        // does on the 2nd+ target), then install into this world.
        let bc = {
            let mut compiler = rt.new_context().expect("compiler ctx");
            PreludeCache::shared()
                .get_or_compile(&mut compiler, &prelude, "dom-prelude.js")
                .expect("get_or_compile")
        };
        bc.install(&mut ctx).expect("install");
        let after_prelude = rt.used_memory();
        print_usage("+prelude install (cached bytecode)", &after_prelude);

        let out = ctx.eval_value(&page, "page.js").expect("page");
        let after_page = rt.used_memory();
        print_usage("+page", &after_page);
        println!("      page -> {}", out.to_display_string());
        drop(out);

        let d = |a: i64, b: i64| kib(b - a);
        println!(
            "    deltas: ctx={:.1}KiB host={:.1}KiB prelude={:.1}KiB page={:.1}KiB total_world={:.1}KiB",
            d(base.malloc_size, after_ctx.malloc_size),
            d(after_ctx.malloc_size, after_host.malloc_size),
            d(after_host.malloc_size, after_prelude.malloc_size),
            d(after_prelude.malloc_size, after_page.malloc_size),
            kib(after_page.malloc_size - base.malloc_size),
        );
        drop(ctx);
        drop(bc);
        let after_drop = rt.used_memory();
        print_usage("after world drop", &after_drop);
        drop(rt);
    }

    // ------------------------------------------------------------------
    // Phase 2 — 50 context cycles on one long-lived runtime (leak check).
    // ------------------------------------------------------------------
    println!("# phase2 cycles: {contexts} create/install/page/drop on one runtime");
    {
        let rt = engine_runtime();
        let bc = {
            let mut compiler = rt.new_context().expect("compiler ctx");
            PreludeCache::shared()
                .get_or_compile(&mut compiler, &prelude, "dom-prelude.js")
                .expect("get_or_compile")
        };
        let baseline = rt.heap_bytes();
        let mut peak_sum = 0i64;
        let mut peak_max = 0i64;
        let t = Instant::now();
        for i in 0..contexts {
            let mut ctx = rt.new_context().expect("context");
            register_hostfns(&mut ctx, hostfns);
            bc.install(&mut ctx).expect("install");
            let _ = ctx.eval_value(&page, "page.js").expect("page");
            let live = rt.heap_bytes();
            let world = live - baseline;
            peak_sum += world;
            peak_max = peak_max.max(world);
            if i < 3 || i + 1 == contexts {
                println!("    cycle {i}: world_heap={:.1}KiB rss={}KiB", kib(world), rss_kib());
            }
            drop(ctx);
        }
        let after = rt.heap_bytes();
        println!(
            "    cycles summary: avg_world={:.1}KiB max_world={:.1}KiB elapsed={:.2?} post_loop_heap={:.1}KiB (baseline {:.1}KiB, drift {:.1}KiB)",
            kib(peak_sum / contexts as i64),
            kib(peak_max),
            t.elapsed(),
            kib(after),
            kib(baseline),
            kib(after - baseline),
        );
        drop(bc);
        drop(rt);
    }

    // ------------------------------------------------------------------
    // Phase 3 — N worlds alive at once on one runtime (the soak shape).
    // ------------------------------------------------------------------
    println!("# phase3 alive: {contexts} worlds held live on one runtime");
    {
        let rt = engine_runtime();
        let bc = {
            let mut compiler = rt.new_context().expect("compiler ctx");
            PreludeCache::shared()
                .get_or_compile(&mut compiler, &prelude, "dom-prelude.js")
                .expect("get_or_compile")
        };
        let baseline = rt.heap_bytes();
        let rss0 = rss_kib();
        let mut kept: Vec<jsrt::Context> = Vec::with_capacity(contexts);
        for i in 0..contexts {
            let mut ctx = rt.new_context().expect("context");
            register_hostfns(&mut ctx, hostfns);
            bc.install(&mut ctx).expect("install");
            let _ = ctx.eval_value(&page, "page.js").expect("page");
            if i < 3 || i + 1 == contexts || (i + 1) % 10 == 0 {
                let live = rt.heap_bytes();
                println!(
                    "    alive {}: total_heap={:.1}KiB per_world={:.1}KiB rss={}KiB",
                    i + 1,
                    kib(live),
                    kib((live - baseline) / (i as i64 + 1)),
                    rss_kib(),
                );
            }
            kept.push(ctx);
        }
        let live = rt.heap_bytes();
        println!(
            "    alive summary: {} worlds, total_heap={:.1}KiB per_world={:.1}KiB rss=+{}KiB per_world_rss={:.1}KiB",
            contexts,
            kib(live),
            kib((live - baseline) / contexts as i64),
            rss_kib() - rss0,
            (rss_kib() - rss0) as f64 / contexts as f64,
        );
        drop(kept);
        drop(bc);
        drop(rt);
    }

    println!("# done. final rss {} KiB", rss_kib());
}