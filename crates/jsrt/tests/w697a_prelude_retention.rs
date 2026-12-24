//! KYVELIX-W697A — per-world prelude source is process-shared; closed worlds
//! leave no engine-global state behind.
//!
//! Two invariants, both required for the W695A closed-tab plateau:
//!
//! 1. The deferred lazy-unit source is memoized on the W345A scan as one
//!    `Arc<str>` per process. Before W697A every world cloned the ~4 MB
//!    monolithic initializer and then grew a fresh `String` to ~4 MB through
//!    repeated `realloc` — ~8 MB of transient garbage per world, which the
//!    create/close soak paid once per tab and which fragmented the process
//!    allocator (the W695A ~1.2 MB/cycle retention).
//! 2. 100 create → install → materialize → drop worlds leave the engine's
//!    process-global registries (host fns, prelude scan memo) exactly at
//!    their pre-soak values.

use jsrt::engine::{JsContextHandle, JsEngine, RuntimeOptions};

fn world() -> Box<dyn JsContextHandle> {
    jsrt::backends::quickjs::QuickJsEngine
        .new_runtime(RuntimeOptions::default())
        .expect("quickjs runtime")
        .new_context()
        .expect("quickjs context")
}

fn eval_str(ctx: &mut dyn JsContextHandle, expr: &str) -> String {
    let code = format!("String({expr})");
    let v = ctx.eval_and_run_jobs(&code, "w697a-probe.js").expect("eval");
    raw_to_string(v.to_json())
}

fn raw_to_string(v: serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s,
        other => other.to_string(),
    }
}

/// Same carrier shape as `w377a_lazy_unit_quickjs::prelude`: a small Tier-1
/// helper body plus one monolithic initializer padded past the 32 KiB
/// lazy-unit threshold.
fn prelude() -> String {
    let mut pad = String::from("var pad = '");
    for _ in 0..4000 {
        pad.push_str("0123456789abcdef");
    }
    pad.push_str("';");
    format!(
        "'use strict';\n\
         const __kyInt = globalThis[Symbol.for('kyvelix.internal')] || (globalThis[Symbol.for('kyvelix.internal')] = Object.create(null));\n\
         function __helper(x) {{ return x + 1; }}\n\
         globalThis.Event = (function () {{\n\
           {pad}\n\
           let fired = 0;\n\
           globalThis.Event = class Event {{ constructor(t) {{ this.type = t; }} }};\n\
           globalThis.document = {{ nodeType: 9, _pad: pad.length, tag: 'doc' }};\n\
           globalThis.Element = class Element {{ constructor() {{ fired = __helper(fired); }} }};\n\
           globalThis.HTMLCanvasElement = class HTMLCanvasElement {{ constructor() {{}} }};\n\
           globalThis.CanvasRenderingContext2D = class CanvasRenderingContext2D {{ constructor() {{}} }};\n\
           __kyInt.ran = (__kyInt.ran || 0) + 1;\n\
           return globalThis.Event;\n\
         }})();\n"
    )
}

/// The memoized unit source must be ONE allocation shared by every world.
#[test]
fn w697a_lazy_unit_source_is_one_shared_allocation() {
    let src = prelude();
    let a = jsrt::lazy_prelude_scan(&src).lazy_unit_source();
    let b = jsrt::lazy_prelude_scan(&src).lazy_unit_source();
    assert!(
        std::sync::Arc::ptr_eq(&a, &b),
        "the deferred unit source must be shared (one Arc<str> per prelude), \
         not rebuilt per world (W697A)"
    );
    assert!(a.len() > 32_768, "unit source is {} B", a.len());
    assert!(a.contains("globalThis.Event = ("), "unit source shape");
}

/// 100 worlds in a row: nothing engine-global accumulates.
#[test]
fn w697a_hundred_worlds_leave_engine_globals_at_baseline() {
    let src = prelude();
    let host_baseline = jsrt::function::registered_host_fn_count();
    // Plateau invariant: the memo holds the prelude under one key from the
    // first world on and never grows afterwards (content-keyed, not
    // world-keyed).
    let mut scans_after_first_world: Option<usize> = None;

    for i in 0..100 {
        let mut c = world();
        let _ = c
            .eval_and_run_jobs(
                "globalThis[Symbol.for('kyvelix.internal')] = Object.create(null);",
                "setup",
            )
            .unwrap();
        let n = jsrt::install_lazy_prelude_unit(
            &mut *c,
            &src,
            &["globalThis[Symbol.for('kyvelix.internal')].extra = 'ran';"],
        )
        .expect("quickjs lazy unit should install");
        assert!(n >= 5, "world {i}: gated globals = {n}");
        // Fire the unit from the shared source, then run a little page work.
        let out = eval_str(
            &mut *c,
            "(function(){ const d = document; for (let k = 0; k < 200; k++) { const e = new Event('x'); void e.type; } return [d.tag, d.nodeType, globalThis[Symbol.for('kyvelix.internal')].ran].join(','); })()",
        );
        assert_eq!(out, "doc,9,1", "world {i}: unit did not materialize");
        scans_after_first_world.get_or_insert_with(jsrt::lazy_prelude_scan_cache_len);
        drop(c);
    }

    assert_eq!(
        jsrt::function::registered_host_fn_count(),
        host_baseline,
        "100 dropped worlds left host fns registered — the world (and everything \
         its closures captured) is retained"
    );
    assert_eq!(
        jsrt::lazy_prelude_scan_cache_len(),
        scans_after_first_world.unwrap_or_default(),
        "the lazy-prelude scan memo grew across worlds (it must be keyed by          prelude content, never by world)"
    );
    assert!(
        jsrt::thread_token_map_entries() <= 1,
        "thread-token map grew to {}",
        jsrt::thread_token_map_entries()
    );
}
