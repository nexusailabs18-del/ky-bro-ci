//! KYVELIX-W87B — wasmtime-backed WebAssembly smoke tests (feature-gated).
//!
//! KYVELIX-W93A adds the JS-function-as-wasm-import coverage: `jsId` imports
//! calling back into the owning context, result marshalling, exception →
//! trap, depth guarding, same-instance refusal, and teardown safety.
//!
//! Run with: `cargo test -p jsrt --features wasm-wasmtime --test wasm_wasmtime -- --test-threads=1`
#![cfg(feature = "wasm-wasmtime")]

use std::sync::Arc;

use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle};
use jsrt::wasm::{global_host, WasmHost};
use jsrt::RuntimeOptions;
use serde_json::json;

/// Hand-assembled wasm binary:
/// `(module (func (export "add") (param i32 i32) (result i32) local.get 0 local.get 1 i32.add))`
const ADD_WASM: &[u8] = &[
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // magic + version
    0x01, 0x07, 0x01, 0x60, 0x02, 0x7f, 0x7f, 0x01, 0x7f, // type: (i32,i32)->i32
    0x03, 0x02, 0x01, 0x00, // func: [type 0]
    0x07, 0x07, 0x01, 0x03, 0x61, 0x64, 0x64, 0x00, 0x00, // export "add" = func 0
    0x0a, 0x09, 0x01, 0x07, 0x00, 0x20, 0x00, 0x20, 0x01, 0x6a, 0x0b, // code
];

#[test]
fn validate_and_compile_hand_built_bytes() {
    let host = WasmHost::new().unwrap();
    assert!(host.validate(ADD_WASM), "hand-built module must validate");
    assert!(
        !host.validate(&[0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0xff]),
        "garbage after header must not validate"
    );
    let id = host.compile(ADD_WASM).unwrap();
    let exports = host.exports(id).unwrap();
    assert_eq!(exports, json!([{ "name": "add", "kind": "func" }]));
    assert!(host.compile(&[0xde, 0xad]).is_err(), "invalid bytes must fail compile");
}

#[test]
fn instantiate_and_call_add() {
    let host = WasmHost::new().unwrap();
    let mid = host.compile(ADD_WASM).unwrap();
    let iid = host.instantiate(mid, &json!({})).unwrap();
    assert_eq!(host.call(iid, "add", &json!([2, 3])).unwrap(), json!([5]));
    assert_eq!(host.call(iid, "add", &json!([-7, 10])).unwrap(), json!([3]));
    assert_eq!(
        host.call(iid, "add", &json!([i32::MAX as i64, 1])).unwrap(),
        json!([i32::MIN as i64])
    );
    assert!(host.call(iid, "nope", &json!([])).is_err());
    assert!(host.call(iid, "add", &json!([1])).is_err(), "arity mismatch must fail");
}

#[test]
fn memory_read_write_grow_and_exports() {
    let host = WasmHost::new().unwrap();
    // wat text is accepted because wasmtime's `wat` feature is enabled.
    let wat = r#"(module
        (memory (export "mem") 1)
        (func (export "store8") (param i32 i32) (local.get 0) (local.get 1) (i32.store8))
        (func (export "load8") (param i32) (result i32) (local.get 0) (i32.load8_u))
    )"#;
    let mid = host.compile(wat.as_bytes()).unwrap();
    let exports = host.exports(mid).unwrap();
    let names: Vec<&str> = exports
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"mem") && names.contains(&"store8") && names.contains(&"load8"));

    let iid = host.instantiate(mid, &json!({})).unwrap();
    assert_eq!(host.mem_size(iid).unwrap(), 1, "1 page = 65536 bytes");
    host.mem_write(iid, 0, &[0xde, 0xad, 0xbe, 0xef]).unwrap();
    assert_eq!(host.mem_read(iid, 0, 4).unwrap(), json!([0xde, 0xad, 0xbe, 0xef]));
    assert!(host.mem_read(iid, 65535, 2).is_err(), "OOB read must fail");

    // Drive the module's own code: store8(4, 0x42); load8(4) == 0x42.
    host.call(iid, "store8", &json!([4, 0x42])).unwrap();
    assert_eq!(host.call(iid, "load8", &json!([4])).unwrap(), json!([0x42]));
    assert_eq!(host.mem_read(iid, 4, 1).unwrap(), json!([0x42]));

    assert_eq!(host.mem_grow(iid, 1).unwrap(), 1, "grow returns old size");
    assert_eq!(host.mem_size(iid).unwrap(), 2);
}

#[test]
fn imports_global_and_memory() {
    let host = WasmHost::new().unwrap();
    let wat = r#"(module
        (import "env" "g" (global i32))
        (import "env" "mem" (memory 1))
        (func (export "getg") (result i32) (global.get 0))
        (func (export "peek") (param i32) (result i32) (local.get 0) (i32.load8_u))
    )"#;
    let mid = host.compile(wat.as_bytes()).unwrap();
    let imports = json!({
        "env": {
            "g": { "kind": "global", "type": "i32", "value": 1234 },
            "mem": { "kind": "memory", "min": 1 }
        }
    });
    let iid = host.instantiate(mid, &imports).unwrap();
    assert_eq!(host.call(iid, "getg", &json!([])).unwrap(), json!([1234]));
    // The imported memory is NOT the instance's exported memory here (module
    // imports its own), so mem_* helpers report "no exported memory".
    assert!(host.mem_size(iid).is_err());
}

#[test]
fn host_fns_callable_from_js_through_seam() {
    let engine = jsrt::backends::quickjs::QuickJsEngine;
    let rt = engine
        .new_runtime(RuntimeOptions {
            enable_wasm: true,
            ..Default::default()
        })
        .unwrap();
    let mut ctx = rt.new_context().unwrap();
    let host = Arc::new(WasmHost::new().unwrap());
    host.install_host_fns(&mut *ctx).unwrap();

    let out = ctx
        .eval(
            r#"(() => {
                const bytes = [0,97,115,109,1,0,0,0, 1,7,1,96,2,127,127,1,127, 3,2,1,0, 7,7,1,3,97,100,100,0,0, 10,9,1,7,0,32,0,32,1,106,11];
                if (typeof __kyvWasmValidate !== 'function') throw new Error('host fns missing');
                if (!__kyvWasmValidate(bytes)) throw new Error('validate failed');
                const mid = __kyvWasmCompile(bytes);
                const iid = __kyvWasmInstantiate(mid, {});
                const r = __kyvWasmCall(iid, 'add', [20, 22]);
                if (r[0] !== 42) throw new Error('add returned ' + r[0]);
                return __kyvWasmExports(mid).map(e => e.name).join(',');
            })()"#,
            "wasm_smoke.js",
        )
        .unwrap();
    assert_eq!(out.to_json(), json!("add"));

    // global_host() singleton works too.
    let host2 = global_host();
    assert!(host2.validate(ADD_WASM));
}

// ---------------------------------------------------------------------------
// KYVELIX-W93A — JS functions as wasm imports (`jsId` bridge)
// ---------------------------------------------------------------------------

/// wat: `(import "env" "log" (func (param i32)))` + `(export "run" (param i32))`
/// — `run(n)` calls the JS import with `n`.
const LOG_WAT: &str = r#"(module
    (import "env" "log" (func $log (param i32)))
    (func (export "run") (param i32) (local.get 0) (call $log))
)"#;

/// wat: `(import "env" "twice" (func (param i32) (result i32)))` +
/// `(export "run" (param i32) (result i32))` — the import's return value
/// becomes the export's return value.
const TWICE_WAT: &str = r#"(module
    (import "env" "twice" (func $twice (param i32) (result i32)))
    (func (export "run") (param i32) (result i32) (local.get 0) (call $twice))
)"#;

/// wat: same shape as [`TWICE_WAT`] but f64 in/out.
const HALF_WAT: &str = r#"(module
    (import "env" "half" (func $half (param f64) (result f64)))
    (func (export "run") (param f64) (result f64) (local.get 0) (call $half))
)"#;

/// Fresh QuickJS context with the wasm host fns installed (the same setup
/// the CDP dispatcher uses per realm).
fn wasm_ctx() -> (
    Box<dyn JsRuntimeHandle>,
    Box<dyn JsContextHandle>,
    Arc<WasmHost>,
) {
    let engine = jsrt::backends::quickjs::QuickJsEngine;
    let rt = engine
        .new_runtime(RuntimeOptions {
            enable_wasm: true,
            ..Default::default()
        })
        .unwrap();
    let mut ctx = rt.new_context().unwrap();
    let host = Arc::new(WasmHost::new().unwrap());
    host.install_host_fns(&mut *ctx).unwrap();
    (rt, ctx, host)
}

/// A JS string literal for `wat` (JSON strings are valid JS strings; the
/// wat sources here are ASCII).
fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap()
}

#[test]
fn js_import_callback_receives_wasm_args() {
    let (_rt, mut ctx, _host) = wasm_ctx();
    let wat = js_str(LOG_WAT);
    let out = ctx
        .eval(
            &format!(
                r#"(() => {{
                    const wat = {wat};
                    const seen = [];
                    const id = __kyvWasmRegFn(function (v) {{ seen.push(v); }});
                    const mid = __kyvWasmCompile(wat);
                    const iid = __kyvWasmInstantiate(mid, {{
                        env: {{ log: {{ kind: 'func', jsId: id, params: ['i32'], results: [] }} }}
                    }});
                    __kyvWasmCall(iid, 'run', [7]);
                    __kyvWasmCall(iid, 'run', [-3]);
                    return seen.join(',');
                }})()"#,
            ),
            "w93a_import.js",
        )
        .unwrap();
    assert_eq!(out.to_json(), json!("7,-3"), "the JS import saw both wasm args");
}

#[test]
fn js_import_bare_spec_links_with_the_modules_declared_signature() {
    // The documented contract is `{"kind":"func","jsId":N}` — no declared
    // types. The bridge must take the signature from the module's own
    // import declaration, so a prelude that only knows "this import is JS
    // function N" still links.
    let (_rt, mut ctx, _host) = wasm_ctx();
    let wat = js_str(LOG_WAT);
    let out = ctx
        .eval(
            &format!(
                r#"(() => {{
                    const wat = {wat};
                    const seen = [];
                    const id = __kyvWasmRegFn(function (v) {{ seen.push(v); }});
                    const mid = __kyvWasmCompile(wat);
                    const iid = __kyvWasmInstantiate(mid, {{
                        env: {{ log: {{ kind: 'func', jsId: id }} }}
                    }});
                    __kyvWasmCall(iid, 'run', [11]);
                    return seen.join(',');
                }})()"#,
            ),
            "w93a_bare_spec.js",
        )
        .unwrap();
    assert_eq!(out.to_json(), json!("11"), "bare jsId spec links and bridges args");
}

#[test]
fn js_import_callback_return_values_bridge_back() {
    let (_rt, mut ctx, _host) = wasm_ctx();
    let twice = js_str(TWICE_WAT);
    let half = js_str(HALF_WAT);
    let out = ctx
        .eval(
            &format!(
                r#"(() => {{
                    // i32 in / i32 out
                    const id = __kyvWasmRegFn(function (v) {{ return v * 2; }});
                    const mid = __kyvWasmCompile({twice});
                    const iid = __kyvWasmInstantiate(mid, {{
                        env: {{ twice: {{ kind: 'func', jsId: id, params: ['i32'], results: ['i32'] }} }}
                    }});
                    const r32 = __kyvWasmCall(iid, 'run', [21]);
                    // f64 in / f64 out (explicit type object on the way in)
                    const idf = __kyvWasmRegFn(function (v) {{ return v / 2; }});
                    const midf = __kyvWasmCompile({half});
                    const iidf = __kyvWasmInstantiate(midf, {{
                        env: {{ half: {{ kind: 'func', jsId: idf, params: ['f64'], results: ['f64'] }} }}
                    }});
                    const r64 = __kyvWasmCall(iidf, 'run', [{{ type: 'f64', value: 5 }}]);
                    return JSON.stringify([r32, r64]);
                }})()"#,
            ),
            "w93a_ret.js",
        )
        .unwrap();
    assert_eq!(out.to_json(), json!("[[42],[2.5]]"));
}

#[test]
fn js_import_callback_exception_becomes_trap_and_context_survives() {
    let (_rt, mut ctx, _host) = wasm_ctx();
    let wat = js_str(LOG_WAT);
    let out = ctx
        .eval(
            &format!(
                r#"(() => {{
                    const wat = {wat};
                    const id = __kyvWasmRegFn(function (v) {{
                        throw new Error('boom from js import');
                    }});
                    const mid = __kyvWasmCompile(wat);
                    const iid = __kyvWasmInstantiate(mid, {{
                        env: {{ log: {{ kind: 'func', jsId: id, params: ['i32'], results: [] }} }}
                    }});
                    let msg = '';
                    try {{ __kyvWasmCall(iid, 'run', [1]); }} catch (e) {{ msg = e.message; }}
                    // The pending exception must have been drained: the
                    // context stays usable after the trapped import.
                    const ok = (function () {{ return 40 + 2; }})();
                    return msg.indexOf('boom from js import') >= 0 && ok === 42;
                }})()"#,
            ),
            "w93a_throw.js",
        )
        .unwrap();
    assert_eq!(out.to_json(), json!(true));
}

#[test]
fn wasm_call_js_host_fn_invokes_registered_callback() {
    let (_rt, mut ctx, _host) = wasm_ctx();
    let out = ctx
        .eval(
            r#"(() => {
                const id = __kyvWasmRegFn(function (a, b) { return [a + b, 'sum']; });
                return JSON.stringify(__kyvWasmCallJs(id, [2, 3]));
            })()"#,
            "w93a_calljs.js",
        )
        .unwrap();
    assert_eq!(out.to_json(), json!("[5,\"sum\"]"));

    // Registering a non-function must be refused.
    assert!(ctx.eval("__kyvWasmRegFn(42)", "w93a_regfn_bad.js").is_err());
    // An unknown id must be refused (not silently ignored).
    assert!(ctx.eval("__kyvWasmCallJs(9999, [])", "w93a_calljs_bad.js").is_err());
}

#[test]
fn js_import_survives_context_teardown_with_a_clean_trap() {
    let (rt, mut ctx1, host) = wasm_ctx();
    let wat = js_str(TWICE_WAT);
    // Instance created in ctx1, holding a JS import from ctx1.
    let iid = {
        let out = ctx1
            .eval(
                &format!(
                    r#"(() => {{
                        const id = __kyvWasmRegFn(function (v) {{ return v * 2; }});
                        const mid = __kyvWasmCompile({wat});
                        return __kyvWasmInstantiate(mid, {{
                            env: {{ twice: {{ kind: 'func', jsId: id, params: ['i32'], results: ['i32'] }} }}
                        }});
                    }})()"#,
                ),
                "w93a_teardown_create.js",
            )
            .unwrap();
        out.to_json().as_u64().expect("instance id")
    };
    assert_eq!(host.stats().modules, 1);
    assert_eq!(host.stats().instances, 1);
    // Tear the owning context down; KYVELIX-W541A tears down its modules and
    // instances too (no cross-context retention, no callback into freed ctx).
    drop(ctx1);
    assert_eq!(host.stats().modules, 0, "modules owned by ctx must be torn down");
    assert_eq!(host.stats().instances, 0, "instances owned by ctx must be torn down");

    // A fresh context (very likely reusing the same address) must not be
    // able to reach into the dead one: the retired instance is unknown.
    let mut ctx2 = rt.new_context().unwrap();
    host.install_host_fns(&mut *ctx2).unwrap();
    let err = ctx2
        .eval(&format!("__kyvWasmCall({iid}, 'run', [21])"), "w93a_teardown_call.js")
        .err()
        .expect("calling an instance whose context died must fail, not crash");
    let msg = err.to_string();
    assert!(
        msg.contains("unknown wasm instance id"),
        "expected a clean 'unknown wasm instance id' trap, got: {msg}"
    );
    // ...and the new context is fully functional.
    let ok = ctx2.eval("40 + 2", "w93a_teardown_ok.js").unwrap();
    assert_eq!(ok.to_json(), json!(42));
}

#[test]
fn wasm_js_import_depth_guard_stops_runaway_recursion() {
    let (_rt, mut ctx, _host) = wasm_ctx();
    let wat = js_str(LOG_WAT);
    let out = ctx
        .eval(
            &format!(
                r#"(() => {{
                    const wat = {wat};
                    // Each level compiles + instantiates a FRESH instance
                    // (so no instance lock is ever contended) and recurses —
                    // the shape that would otherwise grow the native stack
                    // without bound. The guard must stop it.
                    //
                    // The recursion is caught PER LEVEL, not at the top:
                    // QuickJS caps every host-function error message at 255
                    // chars (`JS_ThrowError2`'s `char buf[256]`), and an
                    // uncaught trap accumulates ~100 chars of wrapper text
                    // per level, so a top-level catch would see a truncated
                    // message with the cause cut off. Catching per level
                    // keeps each message short enough to name the reason.
                    const errs = [];
                    const id = __kyvWasmRegFn(function (n) {{
                        if (n >= 200) return;
                        const mid = __kyvWasmCompile(wat);
                        const iid = __kyvWasmInstantiate(mid, {{
                            env: {{ log: {{ kind: 'func', jsId: id, params: ['i32'], results: [] }} }}
                        }});
                        try {{ __kyvWasmCall(iid, 'run', [n + 1]); }}
                        catch (e) {{ errs.push([n, e.message]); }}
                    }});
                    const mid = __kyvWasmCompile(wat);
                    const iid = __kyvWasmInstantiate(mid, {{
                        env: {{ log: {{ kind: 'func', jsId: id, params: ['i32'], results: [] }} }}
                    }});
                    __kyvWasmCall(iid, 'run', [0]);
                    // The depth counter must be balanced again after the
                    // unwind: a fresh, non-recursive import call works.
                    const seen = [];
                    const id2 = __kyvWasmRegFn(function (v) {{ seen.push(v); }});
                    const mid2 = __kyvWasmCompile(wat);
                    const iid2 = __kyvWasmInstantiate(mid2, {{
                        env: {{ log: {{ kind: 'func', jsId: id2, params: ['i32'], results: [] }} }}
                    }});
                    __kyvWasmCall(iid2, 'run', [5]);
                    return JSON.stringify({{
                        levels: errs.length,
                        firstErr: errs.length ? errs[0][1] : null,
                        seen: seen
                    }});
                }})()"#,
            ),
            "w93a_depth.js",
        )
        .unwrap();
    let out_json = out.to_json();
    let s = out_json.as_str().expect("result json");
    let v: serde_json::Value = serde_json::from_str(s).unwrap();
    // The recursion was stopped by the guard, not by the JS `n >= 200`
    // bound, and the guard's message names the reason.
    assert_eq!(v["levels"], json!(1), "exactly one level reports the guard: {v}");
    assert_eq!(v["seen"], json!([5]), "context usable after the unwind: {v}");
    let first = v["firstErr"].as_str().unwrap_or("");
    assert!(
        first.contains("re-entrancy"),
        "guard message must name the reason, got: {first}"
    );
    // ...and a brand-new eval on the same context still works (no stale
    // pending exception left behind by the deep unwind).
    let after = ctx.eval("40 + 2", "w93a_depth_after.js").unwrap();
    assert_eq!(after.to_json(), json!(42));
}

#[test]
fn same_instance_recursion_is_refused_not_deadlocked() {
    let (_rt, mut ctx, _host) = wasm_ctx();
    let wat = js_str(LOG_WAT);
    let out = ctx
        .eval(
            &format!(
                r#"(() => {{
                    const wat = {wat};
                    let msg = null;
                    var iid = 0;
                    const id = __kyvWasmRegFn(function (n) {{
                        try {{ __kyvWasmCall(iid, 'run', [n + 1]); }}
                        catch (e) {{ if (msg === null) msg = e.message; }}
                    }});
                    const mid = __kyvWasmCompile(wat);
                    iid = __kyvWasmInstantiate(mid, {{
                        env: {{ log: {{ kind: 'func', jsId: id, params: ['i32'], results: [] }} }}
                    }});
                    __kyvWasmCall(iid, 'run', [0]);
                    return msg !== null && msg.indexOf('already executing') >= 0;
                }})()"#,
            ),
            "w93a_sameinst.js",
        )
        .unwrap();
    assert_eq!(out.to_json(), json!(true));
}

// ---------------------------------------------------------------------------
// KYVELIX-W541A — bounded wasm tables + context-lifetime teardown
// ---------------------------------------------------------------------------

#[test]
fn w541a_wasm_context_drop_tears_down_all_owned_entries() {
    use jsrt::wasm::WasmHostStats;

    let (_rt, mut ctx, host) = wasm_ctx();
    {
        let out = ctx
            .eval(
                r#"(() => {
                    const wat = `(module
                        (memory (export "mem") 1)
                        (func (export "add") (param i32 i32) (result i32)
                            local.get 0 local.get 1 i32.add)
                    )`;
                    const ids = [];
                    for (let i = 0; i < 3; i++) {
                        const mid = __kyvWasmCompile(wat);
                        const iid = __kyvWasmInstantiate(mid, {});
                        const r = __kyvWasmCall(iid, 'add', [i, 1]);
                        if (r[0] !== i + 1) throw new Error('bad add');
                        ids.push(iid);
                    }
                    return ids.length;
                })()"#,
                "w541a_teardown_multi.js",
            )
            .unwrap();
        assert_eq!(out.to_json(), json!(3));
    }
    assert_eq!(host.stats(), WasmHostStats { modules: 3, instances: 3 });
    drop(ctx);
    assert_eq!(
        host.stats(),
        WasmHostStats { modules: 0, instances: 0 },
        "context drop must release every module/instance owned by the context"
    );
}

#[test]
fn w541a_wasm_retention_plateaus_across_context_cycles() {
    use jsrt::engine::JsEngine;
    use jsrt::wasm::WasmHostStats;

    let engine = jsrt::backends::quickjs::QuickJsEngine;
    let host = Arc::new(WasmHost::new().unwrap());
    let wat = r#"(module
        (memory (export "mem") 4)
        (func (export "add") (param i32 i32) (result i32) local.get 0 local.get 1 i32.add)
    )"#;
    let wat_js = js_str(wat);
    for cycle in 0..40 {
        let rt = engine
            .new_runtime(RuntimeOptions {
                enable_wasm: true,
                ..Default::default()
            })
            .unwrap();
        let mut ctx = rt.new_context().unwrap();
        host.install_host_fns(&mut *ctx).unwrap();
        {
            let out = ctx
                .eval(
                    &format!(
                        r#"(() => {{
                            for (let i = 0; i < 4; i++) {{
                                const mid = __kyvWasmCompile({wat_js});
                                const iid = __kyvWasmInstantiate(mid, {{}});
                                if (__kyvWasmCall(iid, 'add', [i, 2])[0] !== i + 2)
                                    throw new Error('bad add');
                            }}
                            return true;
                        }})()"#
                    ),
                    "w541a_cycle.js",
                )
                .unwrap();
            assert_eq!(out.to_json(), json!(true));
        }
        assert_eq!(
            host.stats(),
            WasmHostStats { modules: 4, instances: 4 },
            "cycle {cycle}: live entries must stay bounded per context"
        );
        drop(ctx);
        assert_eq!(
            host.stats(),
            WasmHostStats { modules: 0, instances: 0 },
            "cycle {cycle}: teardown must return table to empty (no retention growth)"
        );
    }
}

#[test]
fn w541a_wasm_tables_lru_bounded() {
    use jsrt::wasm::{MAX_WASM_INSTANCES, MAX_WASM_MODULES};

    let host = WasmHost::new().unwrap();
    let mut ids = Vec::new();
    for _ in 0..(MAX_WASM_MODULES + 16) {
        ids.push(host.compile(ADD_WASM).unwrap());
    }
    let stats = host.stats();
    assert_eq!(stats.modules, MAX_WASM_MODULES, "module table must be capped");
    assert!(host.exports(ids[0]).is_err(), "oldest module must be evicted");
    assert!(host.exports(*ids.last().unwrap()).is_ok(), "newest module must survive");

    // Touch the oldest surviving module, then add a new one: LRU keeps it.
    let kept = ids[16];
    assert!(host.exports(kept).is_ok());
    let evicted = ids[17];
    let extra = host.compile(ADD_WASM).unwrap();
    assert!(host.exports(kept).is_ok(), "recently used module must survive LRU");
    assert!(host.exports(evicted).is_err(), "least-recently-used module must be evicted");
    assert!(host.exports(extra).is_ok());

    // Standalone instance table is capped and LRU too.
    let mid = host.compile(ADD_WASM).unwrap();
    let mut insts = Vec::new();
    for _ in 0..(MAX_WASM_INSTANCES + 16) {
        insts.push(host.instantiate(mid, &json!({})).unwrap());
    }
    assert_eq!(host.stats().instances, MAX_WASM_INSTANCES, "instance table must be capped");
    assert!(
        host.call(insts[0], "add", &json!([1, 2])).is_err(),
        "oldest instance must be evicted"
    );
    assert_eq!(
        host.call(*insts.last().unwrap(), "add", &json!([1, 2])).unwrap(),
        json!([3]),
        "newest instance must still run"
    );
}
