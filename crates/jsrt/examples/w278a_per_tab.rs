//! KYVELIX-W278A — per-tab root-cause probe: memory attribution + boot time.
//!
//! Controller question (wave 278): real tabs cost ~12 MB each (20k-node page)
//! vs blank tabs ~8–25 KB. Root-cause the attribution:
//!   * how much is QuickJS heap (`Runtime::used_memory`, the W269A API),
//!   * how much is Rust-side per-context allocation (process RSS − heap),
//!   * how much is the cdp shim world (prelude install).
//! Plus per-tab boot time (world create + prelude install + page eval) on
//! real fixture pages, split into QuickJS-interpreter work (bytecode
//! deserialization + `JS_EvalFunction` execution) vs everything else.
//!
//! Everything here runs through the public jsrt API only — the same calls
//! `QuickJsEngine`/cdp's `get_or_create_js_runtime` make — so the numbers
//! are the jsrt-owned share of a real tab.
//!
//! Phases:
//!   1. attribution — one fresh world, staged heap + RSS deltas
//!      (runtime → context → host fns → console prelude → dom prelude →
//!      fp prelude stand-in → 20k-node page).
//!   2. rust-side — per-context Rust allocation (200 bare contexts).
//!   3. cold/warm prelude cache — hermetic disk tier: source compile vs
//!      disk-blob load vs in-process memory hit, with the
//!      `install_timed` deserialize/execute split.
//!   4. boot — N full worlds: per-stage boot time (steady state).
//!   5. pages — eval time of real fixture-page scripts + the 20k-node page.
//!   6. soak-shape — 50 worlds alive at once: heap vs RSS per world.
//!
//! Env knobs:
//!   KYVELIX_W278A_WORLDS   worlds for phases 4/6 (default 20 / 50)
//!   KYVELIX_W278A_NODES    page node count (default 20000)
//!   KYVELIX_W278A_PRELUDE  dom prelude path (default: crate-relative
//!                          `../cdp/src/prelude.js`)
//!
//! Run (release — interpreter timings in a debug build are meaningless):
//!   cargo run --release -p jsrt --example w278a_per_tab

use std::path::PathBuf;
use std::time::Instant;

use jsrt::runtime::{MemoryUsage, Runtime, RuntimeOptions};
use jsrt::snapshot::PreludeCache;

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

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

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Crate-relative path (examples compile with CARGO_MANIFEST_DIR baked in).
fn crate_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel)
}

fn dom_prelude_src() -> String {
    let path = std::env::var("KYVELIX_W278A_PRELUDE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| crate_path("../cdp/src/prelude.js"));
    match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cannot read dom prelude at {}: {e}", path.display());
            std::process::exit(2);
        }
    }
}

/// Extract the concatenated inline `<script>` bodies of an HTML fixture
/// (what the page's JS execution costs the engine, minus the DOM shim).
fn fixture_scripts(rel: &str) -> Option<String> {
    let path = crate_path(rel);
    let html = std::fs::read_to_string(&path).ok()?;
    let bytes = html.as_bytes();
    let mut out = String::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"<script") {
            // skip to the end of the open tag
            let mut j = i + 7;
            while j < bytes.len() && bytes[j] != b'>' {
                j += 1;
            }
            j += 1; // past '>'
            let start = j;
            while j + 8 < bytes.len() && !bytes[j..].starts_with(b"</script>") {
                j += 1;
            }
            if start <= j && j <= bytes.len() {
                out.push_str(&html[start..j]);
                out.push('\n');
            }
            i = j + 9;
        } else {
            i += 1;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// The console/timer bootstrap cdp installs ahead of the dom prelude
/// (mirror of `w275a_real_prelude.rs`, which mirrors dispatch.rs —
/// including its `globalThis.window = globalThis` self-reference, without
/// which fixture page scripts throw "window is not defined").
const CONSOLE_BOOT: &str = r#"
(function () {
  const noop = function () {};
  globalThis.setTimeout = function (cb, d) { if (typeof cb === 'function') { try { cb(); } catch (e) {} } return 1; };
  globalThis.clearTimeout = noop;
  globalThis.setInterval = function () { return 1; };
  globalThis.clearInterval = noop;
  globalThis.queueMicrotask = function (cb) { if (typeof cb === 'function') { try { cb(); } catch (e) {} } };
  globalThis.requestAnimationFrame = function (cb) { if (typeof cb === 'function') { try { cb(); } catch (e) {} } return 1; };
  globalThis.cancelAnimationFrame = noop;
  globalThis.requestIdleCallback = function (cb) { if (typeof cb === 'function') { try { cb(); } catch (e) {} } return 1; };
  globalThis.cancelIdleCallback = noop;
  const c = { log: noop, warn: noop, error: noop, info: noop, debug: noop, trace: noop, dir: noop, group: noop, groupEnd: noop, table: noop, time: noop, timeEnd: noop, timeLog: noop, assert: noop, count: noop, clear: noop };
  globalThis.console = c;
  if (typeof globalThis.window === 'undefined') globalThis.window = globalThis;
})();
"#;

/// Stand-in for the fp-crate fingerprint prelude (`fp::prelude::
/// fingerprint_prelude`, generated per persona — fp is not a jsrt
/// dependency, so this is a same-scale synthetic of ~48 KB with the same
/// construct mix: many small IIFE patches over the global surface).
fn fp_prelude_standin() -> String {
    let mut out = String::from("(function () {\n'use strict';\nconst __kyInt = globalThis[Symbol.for('kyvelix.internal')] || (globalThis[Symbol.for('kyvelix.internal')] = Object.create(null));\n");
    for i in 0..600 {
        out.push_str(&format!(
            "try {{ Object.defineProperty(globalThis, '__kyFp{i}', {{ value: function __kyFpFn{i}(a, b) {{ return (a || 0) + (b || 0) + {i}; }}, writable: true, enumerable: false, configurable: true }}); }} catch (_) {{}}\n"
        ));
        if i % 3 == 0 {
            out.push_str(&format!(
                "try {{ Object.defineProperty(navigator, '__kyNav{i}', {{ get: function () {{ return {i}; }}, enumerable: false, configurable: true }}); }} catch (_) {{}}\n"
            ));
        }
    }
    out.push_str("globalThis.__kyFpDone = true;\n})();\n");
    out
}

/// A 20k-node DOM-like page: forest of plain objects with children,
/// attributes, a style bag and a listener closure — the JS-heap analogue
/// of a parsed 20k-node page (same shape W275A measured).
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

/// Extract distinct `__kyvelix_*` host-fn identifiers from prelude source.
fn hostfn_names(src: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let bytes = src.as_bytes();
    let needle = b"__kyvelix_";
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let mut j = i + needle.len();
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            let name = &src[i..j];
            if !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
            i = j;
        } else {
            i += 1;
        }
    }
    names
}

/// Engine-path runtime: unlimited memory + property source locations (what
/// `QuickJsEngine::new_runtime` builds).
fn engine_runtime() -> Runtime {
    let rt = Runtime::with_options(RuntimeOptions {
        memory_limit: 0,
        ..RuntimeOptions::default()
    })
    .expect("runtime");
    rt.set_prop_source_loc(true);
    rt
}

/// Register stub host fns (null-returning) for every `__kyvelix_*` name the
/// dom prelude reaches, mirrored onto `__kyInt` the way cdp does.
fn register_stub_hostfns(ctx: &mut jsrt::Context, names: &[String]) {
    let setup = "globalThis[Symbol.for('kyvelix.internal')] = Object.create(null); 'ok'";
    drop(ctx.eval_value(setup, "setup.js").expect("setup"));
    for n in names {
        ctx.register_fn(n, 6, |_c, _a| Ok(serde_json::json!(null)))
            .expect("register_fn");
    }
    let mirror = "(function(){const I = globalThis[Symbol.for('kyvelix.internal')]; const ns = Object.getOwnPropertyNames(globalThis); for (const n of ns) { if (n.indexOf('__kyvelix_') === 0) { I[n] = globalThis[n]; try { delete globalThis[n]; } catch (_) {} } } })(); 'ok'";
    drop(ctx.eval_value(mirror, "mirror.js").expect("mirror"));
}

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

/// One staged snapshot: (heap_bytes, rss_kib).
type Snap = (i64, u64);

fn snap(rt: &Runtime) -> Snap {
    (rt.used_memory().malloc_size, rss_kib())
}

fn stage_line(tag: &str, before: &Snap, after: &Snap) {
    let heap_d = kib(after.0 - before.0);
    let rss_d = after.1 as f64 - before.1 as f64; // KiB delta
    let rust_d = rss_d - heap_d;
    println!(
        "    W278A stage {tag:<26} heap={:+9.1}KiB rss={:+9.1}KiB rust_side={:+9.1}KiB",
        heap_d, rss_d, rust_d
    );
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

fn main() {
    let worlds_boot = env_usize("KYVELIX_W278A_WORLDS", 20);
    let worlds_soak = env_usize("KYVELIX_W278A_SOAK", 50);
    let nodes = env_usize("KYVELIX_W278A_NODES", 20000);
    let dom_src = dom_prelude_src();
    let hostfns = hostfn_names(&dom_src);
    let fp_src = fp_prelude_standin();
    let page = page_script(nodes);

    println!("# KYVELIX-W278A per-tab root cause: worlds_boot={worlds_boot} worlds_soak={worlds_soak} nodes={nodes}");
    println!(
        "# inputs: dom_prelude={}B hostfn_names={} fp_standin={}B page={}B",
        dom_src.len(),
        hostfns.len(),
        fp_src.len(),
        page.len()
    );

    // Clean-process teardown probe: `KYVELIX_W278A_ONLY=drop` runs ONLY
    // the sequential world create/drop cycles — the production question
    // ("close a tab, does its heap come back?") with no earlier phases.
    if std::env::var("KYVELIX_W278A_ONLY").as_deref() == Ok("drop") {
        println!("# phase-drop-only: sequential full-world create/drop on ONE runtime");
        let dom_src = dom_prelude_src();
        let page = page_script(env_usize("KYVELIX_W278A_NODES", 20_000));
        let hostfns = hostfn_names(&dom_src);
        let rt = engine_runtime();
        let base = rt.used_memory().malloc_size;
        let mut prev_after_drop = base;
        for i in 0..10 {
            let mut ctx = rt.new_context().expect("ctx");
            register_stub_hostfns(&mut ctx, &hostfns);
            drop(ctx.eval_value(CONSOLE_BOOT, "console-boot.js").expect("boot"));
            let bc = {
                let mut compiler = rt.new_context().expect("compiler ctx");
                PreludeCache::shared()
                    .get_or_compile(&mut compiler, &dom_src, "dom-prelude.js")
                    .expect("compile")
            };
            bc.install(&mut ctx).expect("dom");
            drop(ctx.eval_value(&fp_src, "fp-prelude.js").expect("fp"));
            let out = ctx.eval_value(&page, "page.js").expect("page");
            drop(out);
            let peak = rt.used_memory().malloc_size;
            drop(bc);
            drop(ctx);
            let after_drop = rt.used_memory().malloc_size;
            // Simulate the NEXT tab's first allocation (its prelude
            // install crosses the 1 MiB GC threshold → a collection runs).
            let mut next = rt.new_context().expect("next ctx");
            drop(next
                .eval_value("globalThis.__warm = new Array(200000).fill(1.1); 'ok'", "warm.js")
                .expect("warm"));
            drop(next);
            let after_next = rt.used_memory().malloc_size;
            println!(
                "    W278A dropcycle {i}: peak={:+9.1}KiB after_drop={:+9.1}KiB (retained_vs_prev_drop={:+8.1}KiB) after_next_tab_boot={:+9.1}KiB",
                kib(peak - base),
                kib(after_drop - base),
                kib(after_drop - prev_after_drop),
                kib(after_next - base),
            );
            prev_after_drop = after_drop;
        }
        println!(
            "    W278A dropcycle summary: base={:.1}KiB retained_after_10_cycles={:.1}KiB (bounded if ~= one world's cyclic garbage, leaking if ~10x)",
            kib(base),
            kib(prev_after_drop - base),
        );
        return;
    }

    // Clean-process Rust-side probe: `KYVELIX_W278A_ONLY=rust` runs ONLY
    // phase 2, so the RSS baseline is a fresh process with no earlier
    // phases' allocator high-water mark.
    if std::env::var("KYVELIX_W278A_ONLY").as_deref() == Ok("rust") {
        println!("# phase2-only rust-side: 200 bare contexts on one runtime (fresh process)");
        let rt = engine_runtime();
        let h0 = rt.used_memory().malloc_size;
        let r0 = rss_kib();
        let n = 200usize;
        let mut kept: Vec<jsrt::Context> = Vec::with_capacity(n);
        for _ in 0..n {
            kept.push(rt.new_context().expect("ctx"));
        }
        let h1 = rt.used_memory().malloc_size;
        let r1 = rss_kib();
        println!(
            "    W278A rust-only: heap={:.1}KiB/ctx rss={:.1}KiB/ctx rust_side={:.1}KiB/ctx (n={n}, rss {} -> {} KiB)",
            kib((h1 - h0) / n as i64),
            (r1 - r0) as f64 / n as f64,
            (r1 - r0) as f64 / n as f64 - kib((h1 - h0) / n as i64),
            r0,
            r1,
        );
        drop(kept);
        let h2 = rt.used_memory().malloc_size;
        let r2 = rss_kib();
        println!(
            "    W278A rust-only after drop: heap={:.1}KiB (baseline {:.1}KiB) rss={}KiB (baseline {r0}KiB)",
            kib(h2),
            kib(h0),
            r2,
        );
        return;
    }

    // ------------------------------------------------------------------
    // Phase 1 — memory attribution: one fresh world, staged.
    // ------------------------------------------------------------------
    println!("# phase1 attribution: one fresh world (runtime+ctx+hostfns+console+dom+fp+page)");
    {
        let rt = engine_runtime();
        let s0 = snap(&rt);
        print_usage("baseline (runtime)", &rt.used_memory());

        let mut ctx = rt.new_context().expect("context");
        let s1 = snap(&rt);
        stage_line("runtime-new", &s0, &s1);
        print_usage("+new_context (intrinsics+W82C shims)", &rt.used_memory());

        register_stub_hostfns(&mut ctx, &hostfns);
        let s2 = snap(&rt);
        stage_line("+host fns", &s1, &s2);

        drop(ctx.eval_value(CONSOLE_BOOT, "console-boot.js").expect("boot"));
        let s3 = snap(&rt);
        stage_line("+console prelude", &s2, &s3);

        // dom prelude: hermetic cold compile (fresh disk dir), then install.
        let cold_dir = std::env::temp_dir().join(format!("w278a-cold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cold_dir);
        std::fs::create_dir_all(&cold_dir).expect("cold dir");
        let cold_cache = PreludeCache::with_disk_dir(Some(cold_dir.clone()));
        let t = Instant::now();
        let dom_bc = {
            let mut compiler = rt.new_context().expect("compiler ctx");
            cold_cache
                .get_or_compile(&mut compiler, &dom_src, "dom-prelude.js")
                .expect("cold compile")
        };
        let cold_compile_us = t.elapsed().as_micros();
        let bc_len = dom_bc.bytecode_len();
        let t = Instant::now();
        dom_bc.install(&mut ctx).expect("dom install");
        let cold_install_us = t.elapsed().as_micros();
        let s4 = snap(&rt);
        stage_line("+dom prelude (cold install)", &s3, &s4);
        println!(
            "    W278A dom-prelude bytecode={}KiB cold_compile={}us cold_install={}us",
            bc_len / 1024,
            cold_compile_us,
            cold_install_us
        );

        drop(ctx.eval_value(&fp_src, "fp-prelude.js").expect("fp"));
        let s5 = snap(&rt);
        stage_line("+fp prelude (stand-in)", &s4, &s5);

        let t = Instant::now();
        let out = ctx.eval_value(&page, "page.js").expect("page");
        let page_us = t.elapsed().as_micros();
        drop(out);
        let s6 = snap(&rt);
        stage_line("+page (20k nodes)", &s5, &s6);
        println!("    W278A page eval: {page_us}us -> {nodes} nodes");

        let total_heap = kib(s6.0 - s0.0);
        let total_rss = s6.1 as f64 - s0.1 as f64;
        println!(
            "    W278A world total: heap={total_heap:.1}KiB rss={total_rss:.1}KiB rust_side={:.1}KiB",
            total_rss - total_heap
        );
        print_usage("final world", &rt.used_memory());

        // drop the world; what comes back?
        drop(ctx);
        drop(dom_bc);
        let s7 = snap(&rt);
        println!(
            "    W278A after world drop: heap={:.1}KiB (baseline {:.1}KiB) rss={}KiB (baseline {}KiB)",
            kib(s7.0),
            kib(s0.0),
            s7.1,
            s0.1
        );
        let _ = std::fs::remove_dir_all(&cold_dir);
        drop(rt);
    }

    // ------------------------------------------------------------------
    // Phase 1b — teardown bisect: which stage's heap survives a context
    // drop, and is it reclaimed by the NEXT GC (self-healing cyclic
    // garbage) or held by a live reference (a real leak)?
    // Fresh runtime per variant, so nothing carries over.
    // ------------------------------------------------------------------
    println!("# phase1b teardown bisect: fresh runtime per variant + post-drop GC probe");
    {
        // (variant name, with_console, with_hostfns, with_dom, with_fp, with_page)
        let variants: [(&str, bool, bool, bool, bool, bool); 7] = [
            ("bare", false, false, false, false, false),
            ("+console", true, false, false, false, false),
            ("+hostfns", false, true, false, false, false),
            ("+console+hostfns", true, true, false, false, false),
            ("+console+hostfns+dom", true, true, true, false, false),
            ("+console+hostfns+dom+fp", true, true, true, true, false),
            ("+console+hostfns+dom+fp+page", true, true, true, true, true),
        ];
        for (name, w_console, w_host, w_dom, w_fp, w_page) in variants {
            let rt = engine_runtime();
            let base = rt.used_memory().malloc_size;
            let dom_bc = if w_dom {
                let cold_dir = std::env::temp_dir().join(format!("w278a-bi-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&cold_dir);
                std::fs::create_dir_all(&cold_dir).expect("bi dir");
                let bc = {
                    let mut compiler = rt.new_context().expect("compiler ctx");
                    PreludeCache::with_disk_dir(Some(cold_dir.clone()))
                        .get_or_compile(&mut compiler, &dom_src, "dom-prelude.js")
                        .expect("bi compile")
                };
                let _ = std::fs::remove_dir_all(&cold_dir);
                Some(bc)
            } else {
                None
            };
            let mut ctx = rt.new_context().expect("ctx");
            if w_host {
                register_stub_hostfns(&mut ctx, &hostfns);
            }
            if w_console {
                drop(ctx.eval_value(CONSOLE_BOOT, "console-boot.js").expect("boot"));
            }
            if let Some(bc) = &dom_bc {
                bc.install(&mut ctx).expect("dom");
            }
            if w_fp {
                drop(ctx.eval_value(&fp_src, "fp-prelude.js").expect("fp"));
            }
            if w_page {
                let out = ctx.eval_value(&page, "page.js").expect("page");
                drop(out);
            }
            let peak = rt.used_memory().malloc_size;
            let base_objs = rt.used_memory().obj_count;
            drop(ctx);
            drop(dom_bc);
            let after_drop = rt.used_memory();
            let drop_objs = after_drop.obj_count;
            // GC probe: allocate ~16 MB of junk in a second context — the
            // 1 MiB threshold GC fires and collects anything unreachable.
            {
                let mut probe = rt.new_context().expect("probe ctx");
                let junk = "globalThis.__junk = new Array(4 * 1024 * 1024).fill(1.1); 'ok'";
                drop(probe.eval_value(junk, "junk.js").expect("junk"));
                drop(probe);
            }
            let after_gc = rt.used_memory();
            println!(
                "    W278A teardown {name:<28} world={:+9.1}KiB after_drop_retained={:+9.1}KiB after_gc_retained={:+9.1}KiB (obj {} -> {} -> {})",
                kib(peak - base),
                kib(after_drop.malloc_size - base),
                kib(after_gc.malloc_size - base),
                base_objs,
                drop_objs,
                after_gc.obj_count,
            );
            drop(rt);
        }
    }

    // ------------------------------------------------------------------
    // Phase 2 — Rust-side per-context allocation (bare contexts, no page).
    // ------------------------------------------------------------------
    println!("# phase2 rust-side: 200 bare contexts on one runtime");
    {
        let rt = engine_runtime();
        let h0 = rt.used_memory().malloc_size;
        let r0 = rss_kib();
        let n = 200usize;
        let mut kept: Vec<jsrt::Context> = Vec::with_capacity(n);
        for _ in 0..n {
            kept.push(rt.new_context().expect("ctx"));
        }
        let h1 = rt.used_memory().malloc_size;
        let r1 = rss_kib();
        println!(
            "    W278A per-context rust-side: heap={:.1}KiB/ctx rss={:.1}KiB/ctx rust={:.1}KiB/ctx (n={n})",
            kib((h1 - h0) / n as i64),
            (r1 - r0) as f64 / n as f64,
            (r1 - r0) as f64 / n as f64 - kib((h1 - h0) / n as i64)
        );
        drop(kept);
        let h2 = rt.used_memory().malloc_size;
        let r2 = rss_kib();
        println!(
            "    W278A after drop: heap={:.1}KiB (baseline {:.1}KiB) rss={}KiB (baseline {r0}KiB)",
            kib(h2),
            kib(h0),
            r2
        );
        drop(rt);
    }

    // ------------------------------------------------------------------
    // Phase 3 — prelude cache tiers: cold compile / disk load / memory hit.
    // ------------------------------------------------------------------
    println!("# phase3 prelude cache tiers (dom prelude)");
    {
        // (a) hermetic cold: fresh dir → source compile + disk store.
        let cold_dir = std::env::temp_dir().join(format!("w278a-tier-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cold_dir);
        std::fs::create_dir_all(&cold_dir).expect("tier dir");
        let rt = engine_runtime();
        let t = Instant::now();
        let bc_cold = {
            let mut c = rt.new_context().expect("ctx");
            PreludeCache::with_disk_dir(Some(cold_dir.clone()))
                .get_or_compile(&mut c, &dom_src, "dom-prelude.js")
                .expect("cold")
        };
        let cold_us = t.elapsed().as_micros();

        // (b) disk load: a second cache object over the same dir.
        let t = Instant::now();
        let bc_disk = {
            let mut c = rt.new_context().expect("ctx");
            PreludeCache::with_disk_dir(Some(cold_dir.clone()))
                .get_or_compile(&mut c, &dom_src, "dom-prelude.js")
                .expect("disk")
        };
        let disk_us = t.elapsed().as_micros();

        // (c) memory hit: same cache object again.
        let warm_cache = PreludeCache::with_disk_dir(Some(cold_dir.clone()));
        let t = Instant::now();
        let _bc_warm = {
            let mut c = rt.new_context().expect("ctx");
            warm_cache
                .get_or_compile(&mut c, &dom_src, "dom-prelude.js")
                .expect("warm")
        };
        let mem_us = t.elapsed().as_micros();

        // (d) install split: deserialize (JS_ReadObject) vs execute
        // (JS_EvalFunction — the QuickJS interpreter running the prelude).
        // The dom prelude's top-level code calls setTimeout, so the console
        // bootstrap must be installed first (as cdp does).
        let mut ctx = rt.new_context().expect("ctx");
        register_stub_hostfns(&mut ctx, &hostfns);
        drop(ctx.eval_value(CONSOLE_BOOT, "console-boot.js").expect("boot"));
        let (read_us, exec_us) = bc_disk.install_timed(&mut ctx).expect("install_timed");
        println!(
            "    W278A dom-prelude tiers: cold_compile={cold_us}us disk_load={disk_us}us memory_hit={mem_us}us | install: read={read_us}us exec={exec_us}us (bytecode {}KiB)",
            bc_cold.bytecode_len() / 1024
        );
        let _ = std::fs::remove_dir_all(&cold_dir);
        drop(rt);
    }

    // ------------------------------------------------------------------
    // Phase 3c — the jsrt-owned `set_prop_source_loc` engine-path knob
    // (W83A: ON for Chrome Error.stack parity): what it costs per world.
    // ------------------------------------------------------------------
    println!("# phase3c prop_source_loc A/B (engine-path default is ON)");
    {
        for on in [true, false] {
            let rt = Runtime::with_options(RuntimeOptions {
                memory_limit: 0,
                ..RuntimeOptions::default()
            })
            .expect("runtime");
            rt.set_prop_source_loc(on);
            let cold_dir = std::env::temp_dir().join(format!("w278a-psl-{on}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&cold_dir);
            std::fs::create_dir_all(&cold_dir).expect("psl dir");
            let t = Instant::now();
            let bc = {
                let mut compiler = rt.new_context().expect("ctx");
                PreludeCache::with_disk_dir(Some(cold_dir.clone()))
                    .get_or_compile(&mut compiler, &dom_src, "dom-prelude.js")
                    .expect("compile")
            };
            let compile_us = t.elapsed().as_micros();
            let bc_len = bc.bytecode_len();
            let mut ctx = rt.new_context().expect("ctx");
            register_stub_hostfns(&mut ctx, &hostfns);
            drop(ctx.eval_value(CONSOLE_BOOT, "console-boot.js").expect("boot"));
            let t = Instant::now();
            bc.install(&mut ctx).expect("install");
            let install_us = t.elapsed().as_micros();
            let heap = rt.used_memory().malloc_size;
            let t = Instant::now();
            let out = ctx.eval_value(&page, "page.js").expect("page");
            drop(out);
            let page_us = t.elapsed().as_micros();
            let heap_after = rt.used_memory().malloc_size;
            println!(
                "    W278A prop_source_loc={on}: compile={compile_us}us bytecode={}KiB install={install_us}us world_heap={:.1}KiB page={page_us}us page_heap={:.1}KiB",
                bc_len / 1024,
                kib(heap),
                kib(heap_after - heap),
            );
            let _ = std::fs::remove_dir_all(&cold_dir);
            drop(rt);
        }
    }

    // ------------------------------------------------------------------
    // Phase 4 — steady-state per-world boot (N worlds, warm cache).
    // ------------------------------------------------------------------
    println!("# phase4 boot: {worlds_boot} full worlds (warm cache)");
    {
        let rt = engine_runtime();
        let dom_bc = {
            let mut compiler = rt.new_context().expect("compiler ctx");
            PreludeCache::shared()
                .get_or_compile(&mut compiler, &dom_src, "dom-prelude.js")
                .expect("compile")
        };
        let mut sum_ctx = 0u128;
        let mut sum_host = 0u128;
        let mut sum_console = 0u128;
        let mut sum_dom = 0u128;
        let mut sum_fp = 0u128;
        let mut sum_page = 0u128;
        let mut sum_total = 0u128;
        let mut max_total = 0u128;
        for i in 0..worlds_boot {
            let t_all = Instant::now();
            let t = Instant::now();
            let mut ctx = rt.new_context().expect("ctx");
            let ctx_us = t.elapsed().as_micros();
            let t = Instant::now();
            register_stub_hostfns(&mut ctx, &hostfns);
            let host_us = t.elapsed().as_micros();
            let t = Instant::now();
            drop(ctx.eval_value(CONSOLE_BOOT, "console-boot.js").expect("boot"));
            let console_us = t.elapsed().as_micros();
            let t = Instant::now();
            dom_bc.install(&mut ctx).expect("dom");
            let dom_us = t.elapsed().as_micros();
            let t = Instant::now();
            drop(ctx.eval_value(&fp_src, "fp-prelude.js").expect("fp"));
            let fp_us = t.elapsed().as_micros();
            let t = Instant::now();
            let out = ctx.eval_value(&page, "page.js").expect("page");
            drop(out);
            let page_us = t.elapsed().as_micros();
            let total_us = t_all.elapsed().as_micros();
            sum_ctx += ctx_us;
            sum_host += host_us;
            sum_console += console_us;
            sum_dom += dom_us;
            sum_fp += fp_us;
            sum_page += page_us;
            sum_total += total_us;
            max_total = max_total.max(total_us);
            if i < 3 || i + 1 == worlds_boot {
                println!(
                    "    W278A world {i}: total={total_us}us (ctx={ctx_us} host={host_us} console={console_us} dom={dom_us} fp={fp_us} page={page_us})"
                );
            }
            drop(ctx);
        }
        let n = worlds_boot as u128;
        println!(
            "    W278A boot avg: total={}us max={max_total}us | ctx={} host={} console={} dom={} fp={} page={}",
            sum_total / n,
            sum_ctx / n,
            sum_host / n,
            sum_console / n,
            sum_dom / n,
            sum_fp / n,
            sum_page / n,
        );
        drop(dom_bc);
        drop(rt);
    }

    // ------------------------------------------------------------------
    // Phase 5 — real fixture-page scripts: eval time in a warm world.
    // ------------------------------------------------------------------
    println!("# phase5 pages: real fixture scripts + 20k-node page (warm world)");
    {
        let rt = engine_runtime();
        let dom_bc = {
            let mut compiler = rt.new_context().expect("compiler ctx");
            PreludeCache::shared()
                .get_or_compile(&mut compiler, &dom_src, "dom-prelude.js")
                .expect("compile")
        };
        let fixtures = [
            ("demo1-spa-scrape", "../../demos/demo1-spa-scrape/fixture.html"),
            ("demo3-fingerprint", "../../demos/demo3-fingerprint/fixture.html"),
            ("fingerprint-probe", "../../tests/fingerprint/probe.html"),
        ];
        for (name, rel) in fixtures {
            let Some(src) = fixture_scripts(rel) else {
                println!("    W278A page {name}: <no inline script>");
                continue;
            };
            let mut ctx = rt.new_context().expect("ctx");
            register_stub_hostfns(&mut ctx, &hostfns);
            drop(ctx.eval_value(CONSOLE_BOOT, "console-boot.js").expect("boot"));
            dom_bc.install(&mut ctx).expect("dom");
            drop(ctx.eval_value(&fp_src, "fp-prelude.js").expect("fp"));
            let t = Instant::now();
            let out = ctx.eval_value(&src, &format!("{name}.js"));
            let us = t.elapsed().as_micros();
            match out {
                Ok(v) => {
                    let s = v.to_display_string();
                    println!("    W278A page {name}: eval={us}us src={}B -> {}", src.len(), &s[..s.len().min(40)]);
                }
                Err(e) => println!("    W278A page {name}: eval={us}us src={}B -> ERR {e}", src.len()),
            }
            drop(ctx);
        }
        drop(dom_bc);
        drop(rt);
    }

    // ------------------------------------------------------------------
    // Phase 6 — soak shape: N worlds alive at once (heap vs RSS).
    // ------------------------------------------------------------------
    println!("# phase6 soak: {worlds_soak} worlds alive on one runtime");
    {
        let rt = engine_runtime();
        let dom_bc = {
            let mut compiler = rt.new_context().expect("compiler ctx");
            PreludeCache::shared()
                .get_or_compile(&mut compiler, &dom_src, "dom-prelude.js")
                .expect("compile")
        };
        let base = rt.used_memory().malloc_size;
        let rss0 = rss_kib();
        let mut kept: Vec<jsrt::Context> = Vec::with_capacity(worlds_soak);
        for i in 0..worlds_soak {
            let mut ctx = rt.new_context().expect("ctx");
            register_stub_hostfns(&mut ctx, &hostfns);
            drop(ctx.eval_value(CONSOLE_BOOT, "console-boot.js").expect("boot"));
            dom_bc.install(&mut ctx).expect("dom");
            drop(ctx.eval_value(&fp_src, "fp-prelude.js").expect("fp"));
            let out = ctx.eval_value(&page, "page.js").expect("page");
            drop(out);
            if i < 3 || (i + 1) % 10 == 0 || i + 1 == worlds_soak {
                let live = rt.used_memory().malloc_size;
                println!(
                    "    W278A alive {}: heap={:.1}KiB per_world_heap={:.1}KiB rss=+{}KiB per_world_rss={:.1}KiB",
                    i + 1,
                    kib(live),
                    kib((live - base) / (i as i64 + 1)),
                    rss_kib() - rss0,
                    (rss_kib() - rss0) as f64 / (i as f64 + 1.0),
                );
            }
            kept.push(ctx);
        }
        let live = rt.used_memory().malloc_size;
        let rss1 = rss_kib();
        println!(
            "    W278A soak summary: {} worlds heap={:.1}KiB per_world_heap={:.1}KiB rss=+{}KiB per_world_rss={:.1}KiB rust_side_per_world={:.1}KiB",
            worlds_soak,
            kib(live),
            kib((live - base) / worlds_soak as i64),
            rss1 - rss0,
            (rss1 - rss0) as f64 / worlds_soak as f64,
            (rss1 - rss0) as f64 / worlds_soak as f64 - kib((live - base) / worlds_soak as i64),
        );
        drop(kept);
        drop(dom_bc);
        drop(rt);
    }

    println!("# done. final rss {} KiB", rss_kib());
}