//! KYVELIX-W167A — 10-target boot, cold vs warm prelude disk cache.
//!
//! Measurement-only example (not a gate, not run by `make test`): it
//! replays the production world-creation path — `QuickJsEngine::compile_prelude`
//! + `install_prelude`, i.e. `snapshot::compile_cached` /
//! `install_for_handle`, the exact calls `cdp` makes per target — for a
//! 10-target boot and reports where the time went, so the W167A disk
//! tier's win is a number rather than a claim.
//!
//! The disk directory comes from the environment
//! (`KYVELIX_PRELUDE_CACHE_DIR` / `KYVELIX_CACHE_DIR` / target-dir — see
//! `jsrt::prelude_disk`), exactly like production, because `jsrt` resolves
//! it once per process. So:
//!
//! ```text
//! KYVELIX_PRELUDE_CACHE_DIR=/tmp/cold cargo run -p jsrt --example prelude_disk_bench   # cold
//! KYVELIX_PRELUDE_CACHE_DIR=/tmp/cold cargo run -p jsrt --example prelude_disk_bench   # warm
//! KYVELIX_PRELUDE_DISK_CACHE=0 ... cargo run -p jsrt --example prelude_disk_bench      # disk off
//! ```
//!
//! A cold boot compiles each prelude once (target 1) and serves targets
//! 2–10 from memory; a warm boot — new process, empty memory — loads the
//! verified blob from disk instead. The difference is the compile pass the
//! disk tier removes.

use std::time::{Duration, Instant};

use jsrt::backends::quickjs::QuickJsEngine;
use jsrt::engine::{JsEngine, JsRuntimeHandle, RuntimeOptions};

/// The production dom prelude (`cdp`'s `prelude.js`) — the dominant cost,
/// included so the headline number is the real one. Compile-only in this
/// example: the shim's `__kyvelix_*` host functions are registered by
/// `cdp` per context, and the measurement that matters here (what the disk
/// tier removes) is the parse+compile pass.
const DOM_PRELUDE: &str = include_str!("../../cdp/src/prelude.js");

/// How many targets (worlds) one boot creates.
const TARGETS: usize = 10;

/// One prelude in the boot set.
struct Prelude {
    name: &'static str,
    source: String,
}

/// A prelude with the dom prelude's *distinct-string* density: nearly
/// every identifier and string literal unique (the real dom prelude names
/// hundreds of distinct DOM APIs), so the compile cost scales the same way.
fn distinct_string_prelude(reps: usize, tag: &str) -> String {
    let mut out = String::from("(function(){\n'use strict';\n");
    for i in 0..reps {
        out.push_str(&format!(
            "function __ky{tag}{i}(o) {{ return o.__kyProp{i}__{i} && o['__kyAttr{i}__{i}'] && o.__kyMethod{i}('__kyArg{i}__{i}') && \"__kyLit{i}__{i}\"; }}\n"
        ));
    }
    out.push_str("globalThis.__kyDone = true;\n})();\n");
    out
}

/// The boot set: the three preludes a real target installs (console shim,
/// dom shim, fingerprint prelude), at their real relative sizes.
fn prelude_set() -> Vec<Prelude> {
    vec![
        Prelude {
            name: "console-prelude.js",
            source: distinct_string_prelude(300, "Console"),
        },
        Prelude {
            name: "dom-prelude.js",
            source: DOM_PRELUDE.to_string(),
        },
        Prelude {
            name: "fingerprint-prelude.js",
            source: distinct_string_prelude(2_000, "Fp"),
        },
    ]
}

/// The globals the dom prelude expects a world to already have.
///
/// The real dispatcher gets them from the console prelude (which defines
/// the timer surface on top of the `__kyvelix_timer_*` host fns) plus
/// `cdp`'s own Web API registry. This measurement only needs the *names*
/// to exist so the prelude's top-level code runs: the compile pass — the
/// thing the disk tier removes — is identical either way.
const WORLD_BOOTSTRAP: &str = r#"
(function () {
    'use strict';
    if (typeof globalThis.window === 'undefined') globalThis.window = globalThis;
    if (typeof globalThis.console === 'undefined') globalThis.console = { log: function () {} };
    const noop = function () { return 0; };
    globalThis.setTimeout = noop;
    globalThis.clearTimeout = noop;
    globalThis.setInterval = noop;
    globalThis.clearInterval = noop;
    globalThis.requestAnimationFrame = noop;
    globalThis.cancelAnimationFrame = noop;
    globalThis.queueMicrotask = function (fn) { try { fn(); } catch (_) {} };
})();
"#;

/// Per-prelude accumulation across the boot.
#[derive(Default)]
struct Row {
    source_bytes: usize,
    compile: Duration,
    install: Duration,
    /// First target that touched the cache (the only one that can miss).
    first_compile: Duration,
    first_mode: String,
}

fn main() {
    let engine = QuickJsEngine;
    let preludes = prelude_set();
    let mut rows: Vec<Row> = preludes.iter().map(|_| Row::default()).collect();

    let boot = Instant::now();
    for target in 0..TARGETS {
        // One runtime per target, like a real tab.
        let rt = engine
            .new_runtime(RuntimeOptions::default())
            .expect("runtime");
        let mut ctx = rt.new_context().expect("context");
        // The world bootstrap is NOT part of the measured set: it is the
        // environment the preludes expect, evaluated once per target before
        // the clock starts.
        ctx.eval(WORLD_BOOTSTRAP, "world-bootstrap.js")
            .expect("world bootstrap");
        for (slot, prelude) in preludes.iter().enumerate() {
            let row = &mut rows[slot];
            row.source_bytes = prelude.source.len();
            let t = Instant::now();
            let bytecode = engine
                .compile_prelude(&mut *ctx, &prelude.source, prelude.name)
                .expect("compile_prelude");
            let compile = t.elapsed();
            let t = Instant::now();
            let mode = engine
                .install_prelude(&mut *ctx, &*bytecode, &prelude.source)
                .expect("install_prelude");
            let install = t.elapsed();
            row.compile += compile;
            row.install += install;
            if target == 0 {
                row.first_compile = compile;
                row.first_mode = format!("{:?}", mode);
            }
        }
    }
    let boot = boot.elapsed();

    let stats = engine.prelude_cache_stats().unwrap_or_default();
    println!("# W167A 10-target boot — prelude disk cache");
    println!(
        "# prelude                 src_KiB  first_compile_ms  first_mode   compile_ms(x10)  install_ms(x10)"
    );
    for (prelude, row) in preludes.iter().zip(&rows) {
        println!(
            "{:<24} {:>8}  {:>16.3}  {:<10}  {:>15.3}  {:>15.3}",
            prelude.name,
            row.source_bytes / 1024,
            row.first_compile.as_secs_f64() * 1e3,
            row.first_mode,
            row.compile.as_secs_f64() * 1e3,
            row.install.as_secs_f64() * 1e3,
        );
    }
    let compile_total: Duration = rows.iter().map(|r| r.compile).sum();
    let install_total: Duration = rows.iter().map(|r| r.install).sum();
    println!(
        "# TOTAL boot={:.3}ms compile={:.3}ms install={:.3}ms",
        boot.as_secs_f64() * 1e3,
        compile_total.as_secs_f64() * 1e3,
        install_total.as_secs_f64() * 1e3
    );
    println!(
        "# cache: entries={} bytes={} memory_hits={} disk_hits={} compiles={}",
        stats.entries, stats.bytes, stats.memory_hits, stats.disk_hits, stats.compiles
    );
}