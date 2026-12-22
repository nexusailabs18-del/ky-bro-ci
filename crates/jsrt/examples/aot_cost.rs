//! KYVELIX-W88B — AOT backend cost probe (feature `backend-aot`).
//!
//! Measures what one tab's JS world costs when the prelude arrives through
//! the AOT backend's three tiers, against the legacy direct-eval path:
//!
//! | tier | path | compile cost |
//! |---|---|---|
//! | baked    | `AotEngine::install_baked` (blob compiled ahead of time) | 0 |
//! | store    | `compile_prelude` (process-wide store hit) + `install_prelude` | 0 after the first world |
//! | disk     | store miss → on-disk blob load (KYVELIX-W136A N4) | 0 on a warm disk |
//! | direct   | `eval_and_run_jobs(source)` (legacy path) | full parse+compile per world |
//!
//! Plus: boot-to-first-world, per-world context creation, eval smoke, and
//! process RSS / engine heap after 10 worlds.
//!
//! KYVELIX-W136A: the shared world runtime is the **default** (N1), so the
//! per-target phase builds its engine explicitly; and the store gained an
//! **on-disk blob cache** (N4), measured in its own phase — a cold boot's
//! compile is replaced by a verified file read.
//!
//! Run:
//!   cargo run --release -p jsrt --features backend-aot --example aot_cost
//!
//! Env knobs:
//!   KYVELIX_BENCH_CONTEXTS   worlds per phase (default 10)
//!   KYVELIX_BENCH_PRELUDE_KB synthetic prelude size in KB (default 1400,
//!                            the real dom prelude is ~1360 KB)
//!   KYVELIX_BENCH_PRELUDE_FILE  read the prelude from a file instead of
//!                            generating it (use the real dom prelude:
//!                            crates/cdp/src/prelude.js, ~2.87 MB). A
//!                            one-statement marker is appended so the
//!                            "world was really built" check works without
//!                            the cdp host-fn surface; it does not change
//!                            the prelude's cost profile.
//!   KYVELIX_BENCH_CACHE_DIR  on-disk blob cache directory for the disk
//!                            phase (default `<temp>/kyvelix-aot-bench`,
//!                            wiped first so the cold numbers are real)

#![cfg(feature = "backend-aot")]

use std::time::Instant;

use jsrt::backends::aot::{AotEngine, AotPreludeBytecode, AotPreludeStore};
use jsrt::engine::{
    JsContextHandle, JsEngine, JsRuntimeHandle, JsValueHandle, RuntimeOptions,
};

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
/// construct mix (same generator as `examples/context_cost.rs`, so the two
/// probes' numbers are comparable).
fn synthetic_prelude(target_bytes: usize) -> String {
    let mut rng = Lcg::new(0x5EED_1234);
    let mut out = String::with_capacity(target_bytes + 4096);
    out.push_str("(function() {\n'use strict';\n");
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

/// Minimal host surface the real dom prelude needs to *execute* in a bare
/// jsrt world (cdp registers the real ones). Timers are no-ops returning an
/// id; nothing on the prelude's top-level path depends on them firing, and
/// every other host reference in the prelude is guarded (`try`/`typeof`).
/// Installing these does not change the prelude's compile/execute cost.
fn noop_host(
    _ctx: &mut dyn JsContextHandle,
    _args: &[Box<dyn JsValueHandle>],
) -> Result<serde_json::Value, String> {
    Ok(serde_json::json!(0))
}

fn install_host_stubs(ctx: &mut dyn JsContextHandle) {
    for (name, len) in [
        ("setTimeout", 2),
        ("clearTimeout", 1),
        ("setInterval", 2),
        ("clearInterval", 1),
        ("requestAnimationFrame", 1),
        ("cancelAnimationFrame", 1),
        ("queueMicrotask", 1),
    ] {
        let _ = ctx.register_fn(name, len, Box::new(noop_host));
    }
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// A fresh world, with the timer host stubs when the prelude needs them.
fn new_world(rt: &dyn JsRuntimeHandle, stubs: bool) -> Box<dyn JsContextHandle> {
    let mut ctx = rt.new_context().expect("world");
    if stubs {
        install_host_stubs(&mut *ctx);
    }
    ctx
}

/// ms with 3 decimals.
fn ms(us: u128) -> f64 {
    us as f64 / 1000.0
}

fn main() {
    let boot = Instant::now();
    let n = env_usize("KYVELIX_BENCH_CONTEXTS", 10);
    let prelude_kb = env_usize("KYVELIX_BENCH_PRELUDE_KB", 1400);
    // A file-provided prelude (the real dom prelude) gets a one-statement
    // marker appended: the world-built check below then works without the
    // cdp host-fn surface, and the prelude's own cost profile is unchanged.
    let prelude = match std::env::var("KYVELIX_BENCH_PRELUDE_FILE") {
        Ok(path) => {
            let src = std::fs::read_to_string(&path).expect("read KYVELIX_BENCH_PRELUDE_FILE");
            format!("{src}\n;globalThis.__kyDone = true;\n")
        }
        Err(_) => synthetic_prelude(prelude_kb * 1024),
    };
    let prelude_from_file = std::env::var_os("KYVELIX_BENCH_PRELUDE_FILE").is_some();

    println!("# aot_cost: engine=aot worlds={n} prelude_kb={prelude_kb}");
    println!("# rss_start_kib={}", rss_kib());

    let engine = AotEngine::new();
    let rt = engine.new_runtime(RuntimeOptions::default()).expect("runtime");
    let mut first = rt.new_context().expect("first world");
    println!("boot_to_first_world_ms={:.3}", ms(boot.elapsed().as_micros()));

    // A prelude that needs the cdp host surface (the real dom prelude calls
    // `setTimeout` at top level) cannot be *executed* in a bare jsrt world.
    // `KYVELIX_BENCH_COMPILE_ONLY=1` measures the compile/store tiers for
    // such a prelude and skips the install tiers.
    let install_phases = std::env::var_os("KYVELIX_BENCH_COMPILE_ONLY").is_none();
    // A file-provided prelude is the real dom prelude: it needs the timer
    // host surface to execute, so every world gets the stubs.
    let stubs = prelude_from_file;
    // Measure one tier per process: later phases in a shared process pay for
    // the earlier phases' heap growth, which would masquerade as a tier
    // regression. `KYVELIX_BENCH_TIER=baked|store|direct|all` (default all).
    let tier = std::env::var("KYVELIX_BENCH_TIER").unwrap_or_else(|_| "all".to_string());
    let want = |name: &str| tier == "all" || tier == name;

    // --- Phase 1: cold compile (the one compile this process pays) --------
    let t = Instant::now();
    let bc = engine
        .compile_prelude(&mut first, &prelude, "prelude.js")
        .expect("compile_prelude");
    let cold_us = t.elapsed().as_micros();
    let blob = bc
        .as_any()
        .downcast_ref::<AotPreludeBytecode>()
        .expect("aot bytecode")
        .as_bytes()
        .to_vec();
    println!(
        "prelude_cold_compile_ms={:.3} bytecode_len={} src_len={}",
        ms(cold_us),
        blob.len(),
        prelude.len()
    );

    // --- Phase 2: per-world context creation (no prelude) -----------------
    let mut create_us = Vec::with_capacity(n);
    let mut bare: Vec<Box<dyn JsContextHandle>> = Vec::with_capacity(n);
    for _ in 0..n {
        let t = Instant::now();
        let ctx = rt.new_context().expect("world");
        create_us.push(t.elapsed().as_micros());
        bare.push(ctx);
    }
    let avg = create_us.iter().sum::<u128>() / create_us.len() as u128;
    println!(
        "world_create_ms avg={:.3} min={:.3} max={:.3}",
        ms(avg),
        ms(*create_us.iter().min().unwrap()),
        ms(*create_us.iter().max().unwrap())
    );
    drop(bare);

    // --- Phase 3: prelude install, three tiers ----------------------------
    // The store-hit probe never executes the prelude (it is a pure store
    // lookup), so it also runs in compile-only mode — that is how the real
    // dom prelude's warm-lookup cost is measured without the cdp host fns.
    if want("store") {
    // Warm store lookup alone: the (len, bytes) identity compare that
    // replaces a full source hash on every world after the first.
    let mut hits = Vec::with_capacity(n);
    for _ in 0..n {
        let mut ctx = new_world(&*rt, stubs);
        let t = Instant::now();
        let bc = engine
            .compile_prelude(&mut ctx, &prelude, "prelude.js")
            .expect("store hit");
        hits.push(t.elapsed().as_micros());
        drop(bc);
    }
    let avg = hits.iter().sum::<u128>() / hits.len() as u128;
    println!(
        "prelude_store_hit_ms avg={:.3} min={:.3} max={:.3}",
        ms(avg),
        ms(*hits.iter().min().unwrap()),
        ms(*hits.iter().max().unwrap())
    );
    }

    // baked: blob compiled ahead of time, zero compile, zero hashing.
    if install_phases && want("baked") {
    let mut baked = Vec::with_capacity(n);
    for _ in 0..n {
        let mut ctx = new_world(&*rt, stubs);
        let t = Instant::now();
        let mode = engine
            .install_baked(&mut ctx, &prelude, &blob, "prelude.js")
            .expect("baked");
        baked.push(t.elapsed().as_micros());
        assert_eq!(mode, jsrt::engine::InstallMode::Bytecode);
        assert_eq!(
            ctx.eval("globalThis.__kyDone", "probe.js").unwrap().to_json(),
            serde_json::json!(true)
        );
    }
    let avg = baked.iter().sum::<u128>() / baked.len() as u128;
    println!(
        "prelude_install_baked_ms avg={:.3} min={:.3} max={:.3}",
        ms(avg),
        ms(*baked.iter().min().unwrap()),
        ms(*baked.iter().max().unwrap())
    );
    }

    // store: process-wide compile-once store hit + install.
    if install_phases && want("store") {
    let mut store = Vec::with_capacity(n);
    for _ in 0..n {
        let mut ctx = new_world(&*rt, stubs);
        let t = Instant::now();
        let bc = engine
            .compile_prelude(&mut ctx, &prelude, "prelude.js")
            .expect("store hit");
        let mode = engine
            .install_prelude(&mut ctx, bc.as_ref(), &prelude)
            .expect("install");
        store.push(t.elapsed().as_micros());
        assert_eq!(mode, jsrt::engine::InstallMode::Bytecode);
        assert_eq!(
            ctx.eval("globalThis.__kyDone", "probe.js").unwrap().to_json(),
            serde_json::json!(true)
        );
    }
    let avg = store.iter().sum::<u128>() / store.len() as u128;
    println!(
        "prelude_install_store_ms avg={:.3} min={:.3} max={:.3}",
        ms(avg),
        ms(*store.iter().min().unwrap()),
        ms(*store.iter().max().unwrap())
    );
    }

    // direct: the legacy path — full parse+compile per world.
    if install_phases && want("direct") {
    let mut direct = Vec::with_capacity(n);
    for _ in 0..n {
        let mut ctx = new_world(&*rt, stubs);
        let t = Instant::now();
        ctx.eval_and_run_jobs(&prelude, "prelude.js").expect("direct");
        direct.push(t.elapsed().as_micros());
        assert_eq!(
            ctx.eval("globalThis.__kyDone", "probe.js").unwrap().to_json(),
            serde_json::json!(true)
        );
    }
    let avg = direct.iter().sum::<u128>() / direct.len() as u128;
    println!(
        "prelude_install_direct_ms avg={:.3} min={:.3} max={:.3}",
        ms(avg),
        ms(*direct.iter().min().unwrap()),
        ms(*direct.iter().max().unwrap())
    );
    }

    // --- Phase 3b: the CURRENT QuickJS backend warm path (vs baseline) ----
    // The production path today: `QuickJsEngine::compile_prelude` →
    // `snapshot::compile_cached`, which SHA-256-hashes the whole source
    // (PreludeKey::of) before the memory lookup. Same prelude, same worlds —
    // this is the number the AOT store's memcmp identity is measured against.
    if want("baseline") {
        use jsrt::backends::quickjs::QuickJsEngine;
        let qjs = QuickJsEngine;
        let qrt = qjs.new_runtime(RuntimeOptions::default()).expect("qjs runtime");
        let mut qctx = qrt.new_context().expect("qjs world");
        // NOTE: Phase 1 already compiled this exact source once in this
        // process (through the AOT engine), so this is the SECOND compile —
        // the runtime's atom table and allocator arenas are warm.
        let t = Instant::now();
        qjs.compile_prelude(&mut qctx, &prelude, "prelude.js").expect("qjs compile");
        println!("quickjs_cold_compile_ms={:.3}", ms(t.elapsed().as_micros()));
        // Same atoms, different source (a one-line prefix changes the hash, so
        // this is a genuine cache miss): separates atom/allocator reuse from
        // anything source-specific.
        let variant = format!("// kyvelix-w88b variant\n{prelude}");
        let t = Instant::now();
        qjs.compile_prelude(&mut qctx, &variant, "prelude.js").expect("qjs compile variant");
        println!(
            "quickjs_variant_compile_ms={:.3} (same atoms, cache miss)",
            ms(t.elapsed().as_micros())
        );
        let mut warm = Vec::with_capacity(n);
        for _ in 0..n {
            let mut ctx = qrt.new_context().expect("qjs world");
            let t = Instant::now();
            let bc = qjs
                .compile_prelude(&mut ctx, &prelude, "prelude.js")
                .expect("qjs warm");
            warm.push(t.elapsed().as_micros());
            drop(bc);
        }
        let avg = warm.iter().sum::<u128>() / warm.len() as u128;
        println!(
            "quickjs_warm_lookup_ms avg={:.3} min={:.3} max={:.3}",
            ms(avg),
            ms(*warm.iter().min().unwrap()),
            ms(*warm.iter().max().unwrap())
        );
    }

    // --- Phase 3c: D3 — shared world runtime (one atom table per process) -
    // QuickJS interns atoms per RUNTIME (`rt->atom_array`), and contexts of
    // one runtime share them automatically. KYVELIX-W136A N1: the shared
    // tier is the DEFAULT now, so the per-target mode is built explicitly
    // here (the escape hatch) — otherwise this phase would measure the
    // shared runtime twice. The design doc's "one interned atom table per
    // process" lever: put every world on ONE runtime. Measured with the
    // engine's own accounting (`JS_ComputeMemoryUsage` includes the atom
    // table), which allocator retention cannot pollute the way an RSS
    // delta can.
    //
    // `KYVELIX_BENCH_TIER=pertarget|shared` measures one mode per process
    // for clean RSS numbers; `all` runs both in one process (the shared
    // phase's RSS delta is then an upper bound: the per-target runtimes'
    // pages may not have returned to the OS yet).
    if want("shared") || want("pertarget") {
        let n_rt = env_usize("KYVELIX_BENCH_SHARED_WORLDS", n);
        // (a) per-target runtimes — the escape-hatch shape: one runtime per
        // world. Built explicitly because the engine's default is shared.
        if want("pertarget") {
            let per_target_engine = AotEngine::with_shared_world_runtime(false);
            let mut rts: Vec<Box<dyn JsRuntimeHandle>> = Vec::with_capacity(n_rt);
            let mut ctxs: Vec<Box<dyn JsContextHandle>> = Vec::with_capacity(n_rt);
            let rss_before = rss_kib();
            for _ in 0..n_rt {
                let rt2 = per_target_engine
                    .new_runtime(RuntimeOptions::default())
                    .expect("per-target runtime");
                let mut ctx = new_world(&*rt2, stubs);
                if install_phases {
                    per_target_engine
                        .install_baked(&mut ctx, &prelude, &blob, "prelude.js")
                        .expect("baked");
                }
                rts.push(rt2);
                ctxs.push(ctx);
            }
            let heap: u64 = rts.iter().map(|r| r.heap_bytes().unwrap_or(0)).sum();
            println!(
                "d3_pertarget worlds={} heap_bytes_total={} heap_bytes_per_world={} rss_delta_kib={}",
                n_rt,
                heap,
                heap / n_rt as u64,
                rss_kib().saturating_sub(rss_before)
            );
            drop(ctxs);
            drop(rts);
        }
        // (b) ONE shared runtime — every world a context on it. This is the
        // engine's default (N1); built explicitly so the phase reads the
        // same whichever way the process default was set.
        if want("shared") {
            let shared_engine = AotEngine::with_shared_world_runtime(true);
            let shared_rt = shared_engine
                .new_runtime(RuntimeOptions::default())
                .expect("shared runtime");
            let shared_before = AotEngine::stats().shared_worlds;
            let mut ctxs: Vec<Box<dyn JsContextHandle>> = Vec::with_capacity(n_rt);
            let rss_before = rss_kib();
            for _ in 0..n_rt {
                let mut ctx = new_world(&*shared_rt, stubs);
                if install_phases {
                    shared_engine
                        .install_baked(&mut ctx, &prelude, &blob, "prelude.js")
                        .expect("baked");
                }
                ctxs.push(ctx);
            }
            assert_eq!(
                AotEngine::stats().shared_worlds,
                shared_before + n_rt as u64,
                "every world must be counted on the shared runtime"
            );
            let heap = shared_rt.heap_bytes().unwrap_or(0);
            println!(
                "d3_shared worlds={} heap_bytes_total={} heap_bytes_per_world={} rss_delta_kib={}",
                n_rt,
                heap,
                heap / n_rt as u64,
                rss_kib().saturating_sub(rss_before)
            );
            drop(ctxs);
        }
    }

    // --- Phase 3d: D4 — compact-bytecode investigation ---------------------
    // Can the blob shrink without losing fingerprint-visible content?
    // `JS_WRITE_OBJ_STRIP_SOURCE` drops the source text (`Function.prototype.
    // toString` reads it) and `JS_WRITE_OBJ_STRIP_DEBUG` drops the pc→line
    // table (`Error.stack` reads it). Measured here: the size win per flag
    // combination, against the `toString()` fidelity loss on a named
    // function — the probe an anti-bot linter actually reads.
    if want("flags") {
        use jsrt::ffi::{JS_WRITE_OBJ_BYTECODE, JS_WRITE_OBJ_STRIP_DEBUG, JS_WRITE_OBJ_STRIP_SOURCE};
        let combos: [(&str, i32); 4] = [
            ("bytecode", JS_WRITE_OBJ_BYTECODE),
            (
                "bytecode+strip_source",
                JS_WRITE_OBJ_BYTECODE | JS_WRITE_OBJ_STRIP_SOURCE,
            ),
            (
                "bytecode+strip_debug",
                JS_WRITE_OBJ_BYTECODE | JS_WRITE_OBJ_STRIP_DEBUG,
            ),
            (
                "bytecode+strip_source+strip_debug",
                JS_WRITE_OBJ_BYTECODE | JS_WRITE_OBJ_STRIP_SOURCE | JS_WRITE_OBJ_STRIP_DEBUG,
            ),
        ];
        // The fidelity probe: a named function whose toString() text must
        // survive the round-trip.
        let fidelity_src =
            "globalThis.__kyFidelityFn = function kyvelixFidelity(a) { return a * 2; };";
        let mut reference = rt.new_context().expect("reference world");
        reference
            .eval_and_run_jobs(fidelity_src, "probe.js")
            .expect("reference eval");
        let want_tostring = reference
            .eval("globalThis.__kyFidelityFn.toString()", "check.js")
            .expect("reference toString")
            .to_display_string();
        for (label, flags) in combos {
            // Size: the real workload compiled with these flags.
            let mut sizer = rt.new_context().expect("sizer world");
            let t = Instant::now();
            let bc = jsrt::snapshot::compile_for_handle_with_flags(
                &mut sizer,
                &prelude,
                "prelude.js",
                flags,
            )
            .expect("compile with flags");
            let compile_us = t.elapsed().as_micros();
            let len = bc.bytecode_len();
            // Fidelity: the same flags on the probe source, installed into a
            // fresh world, then toString() compared against source eval.
            let mut probe = rt.new_context().expect("probe world");
            let fidelity_bc = jsrt::snapshot::compile_for_handle_with_flags(
                &mut probe,
                fidelity_src,
                "probe.js",
                flags,
            )
            .expect("compile fidelity");
            let mode = jsrt::snapshot::install_for_handle(&mut probe, &fidelity_bc, fidelity_src)
                .expect("install fidelity");
            let got = probe
                .eval("globalThis.__kyFidelityFn.toString()", "check.js")
                .expect("probe toString")
                .to_display_string();
            println!(
                "d4_flags label={} blob_len={} src_len={} ratio={:.2} compile_ms={:.3} install={} toString={}",
                label,
                len,
                prelude.len(),
                len as f64 / prelude.len() as f64,
                ms(compile_us),
                mode.label(),
                if got == want_tostring { "exact" } else { "LOSS" }
            );
        }
    }

    // --- Phase 3e: N4 — the on-disk blob cache -----------------------------
    // A blob published by one boot is loaded by the next: the cold-boot
    // cost is a verified file read instead of the full parse+compile.
    // Measured with FRESH `AotPreludeStore` instances (cold memory every
    // time), which is exactly what a new process pays.
    //
    // `KYVELIX_BENCH_CACHE_DIR` pins the cache directory (default
    // `<temp>/kyvelix-aot-bench`); it is wiped first so the cold numbers
    // are real.
    if want("disk") {
        use std::path::PathBuf;
        use std::sync::Arc;
        let dir = std::env::var_os("KYVELIX_BENCH_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("kyvelix-aot-bench"));
        let _ = std::fs::remove_dir_all(&dir);
        // Per-target runtimes keep the shared runtime's state out of the
        // numbers (the shared tier is the default since N1).
        let disk_engine = AotEngine::with_shared_world_runtime(false);
        let rt_disk = disk_engine
            .new_runtime(RuntimeOptions::default())
            .expect("disk runtime");

        // (a) Boot 1 — cold memory, cold disk: the compile a first boot
        //     pays, plus the publish that follows it.
        let store1 = AotPreludeStore::with_disk_dir(Some(dir.clone()));
        let mut ctx = new_world(&*rt_disk, stubs);
        let t = Instant::now();
        let blob1 = store1
            .warm(&mut ctx, &prelude, "prelude.js")
            .expect("cold compile");
        let compile_us = t.elapsed().as_micros();
        let s1 = store1.stats();
        println!(
            "disk_cold_compile_ms={:.3} bytecode_len={} disk_stores={} disk_hits={}",
            ms(compile_us),
            blob1.bytecode_len(),
            s1.disk_stores,
            s1.disk_hits
        );
        drop(blob1);
        drop(ctx);
        drop(store1);

        // (b) Boot 2 — cold memory, warm disk: the verified load that
        //     replaces the compile, then the install of the loaded blob.
        let store2 = AotPreludeStore::with_disk_dir(Some(dir.clone()));
        let mut ctx = new_world(&*rt_disk, stubs);
        let t = Instant::now();
        let blob2 = store2
            .warm(&mut ctx, &prelude, "prelude.js")
            .expect("disk load");
        let load_us = t.elapsed().as_micros();
        let s2 = store2.stats();
        println!(
            "disk_warm_load_ms={:.3} disk_hits={} warms={} bytecode_len={}",
            ms(load_us),
            s2.disk_hits,
            s2.warms,
            blob2.bytecode_len()
        );
        if install_phases {
            let t = Instant::now();
            let mode = disk_engine
                .install_prelude(
                    &mut ctx,
                    &AotPreludeBytecode::from_arc(Arc::clone(&blob2)),
                    &prelude,
                )
                .expect("disk install");
            assert_eq!(mode, jsrt::engine::InstallMode::Bytecode);
            assert_eq!(
                ctx.eval("globalThis.__kyDone", "probe.js")
                    .unwrap()
                    .to_json(),
                serde_json::json!(true)
            );
            println!("disk_install_ms={:.3}", ms(t.elapsed().as_micros()));
        }

        // (c) Boot 3 — cold memory, cold disk (an empty directory): the
        //     baseline the disk tier is measured against.
        let store3 = AotPreludeStore::with_disk_dir(Some(dir.join("cold")));
        let mut ctx = new_world(&*rt_disk, stubs);
        let t = Instant::now();
        let blob3 = store3
            .warm(&mut ctx, &prelude, "prelude.js")
            .expect("cold compile");
        let baseline_us = t.elapsed().as_micros();
        println!(
            "disk_cold_boot_compile_ms={:.3} bytecode_len={}",
            ms(baseline_us),
            blob3.bytecode_len()
        );
        println!(
            "disk_speedup={:.1}x (cold compile {:.3} ms → warm load {:.3} ms)",
            compile_us as f64 / load_us.max(1) as f64,
            ms(compile_us),
            ms(load_us)
        );
    }

    // --- Phase 4: eval smoke ---------------------------------------------
    let mut ctx = new_world(&*rt, stubs);
    if install_phases {
        engine
            .install_baked(&mut ctx, &prelude, &blob, "prelude.js")
            .expect("baked");
    }
    let iters = 1000usize;
    let t = Instant::now();
    for _ in 0..iters {
        let _ = ctx.eval("1+1", "smoke.js").expect("eval");
    }
    println!(
        "eval_smoke_us avg={:.3} (n={})",
        t.elapsed().as_micros() as f64 / iters as f64,
        iters
    );
    let t = Instant::now();
    let page = ctx.eval_and_run_jobs(PAGE_SCRIPT, "page.js").expect("page");
    println!(
        "page_script_ms={:.3} result={}",
        ms(t.elapsed().as_micros()),
        page.to_display_string()
    );

    // --- Phase 5: footprint after n worlds --------------------------------
    let mut live: Vec<Box<dyn JsContextHandle>> = Vec::with_capacity(n);
    for _ in 0..n {
        let mut ctx = new_world(&*rt, stubs);
        if install_phases {
            engine
                .install_baked(&mut ctx, &prelude, &blob, "prelude.js")
                .expect("baked");
        }
        live.push(ctx);
    }
    println!(
        "rss_after_{}_worlds_kib={} heap_bytes={:?}",
        n,
        rss_kib(),
        rt.heap_bytes()
    );

    // --- Phase 6: AOT counters -------------------------------------------
    let s = AotEngine::stats();
    println!(
        "aot_stats warms={} warm_us={} store_hits={} worlds_created={} shared_worlds={} baked_installs={} bytecode_installs={} fallback_installs={} direct_installs={} blob_evictions={} install_us={} disk_hits={} disk_stores={} disk_evictions={} disk_load_us={}",
        s.warms, s.warm_us, s.store_hits, s.worlds_created, s.shared_worlds, s.baked_installs, s.bytecode_installs,
        s.fallback_installs, s.direct_installs, s.blob_evictions, s.install_us, s.disk_hits, s.disk_stores,
        s.disk_evictions, s.disk_load_us
    );
    let (baked_entries, baked_bytes) = AotEngine::baked_footprint();
    println!("aot_baked_registry entries={baked_entries} bytes={baked_bytes}");
    let cache = engine.prelude_cache_stats().expect("stats");
    println!(
        "aot_cache entries={} bytes={} memory_hits={} disk_hits={} compiles={}",
        cache.entries, cache.bytes, cache.memory_hits, cache.disk_hits, cache.compiles
    );
    println!("# total_ms={:.3}", ms(boot.elapsed().as_micros()));
}