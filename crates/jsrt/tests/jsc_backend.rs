//! `backend-jsc` integration tests — **real** JavaScriptCore (KYVELIX-W279A-FU).
//!
//! Unlike the `backend-v8` suite (which pins the *skeleton* contract), these
//! exercise the real engine end to end through the engine-agnostic seam
//! (`JsEngine` → `JsRuntimeHandle` → `JsContextHandle`), exactly the way the
//! CDP dispatcher drives a backend: build the engine, create a runtime +
//! context, install the Web API registry, then eval page scripts.
//!
//! The whole file is compiled out unless `backend-jsc` is enabled, so
//! `cargo test -p jsrt` (default features) never builds or runs it.
//!
//! What is pinned here:
//!
//! 1. the engine reports itself as a **real**, initialized JSC backend;
//! 2. evaluation works for every primitive, object and array shape;
//! 3. exceptions surface as typed `JsError::Exception` with JSC's own
//!    `name` / `message` / `stack` (not a QuickJS-shaped error);
//! 4. `eval_with_timeout` really interrupts a runaway script;
//! 5. host functions (`register_fn` / `register_fn_js`) are callable from
//!    JS and can raise JS exceptions;
//! 6. `run_jobs` drains the microtask queue;
//! 7. the selector routes to JSC when forced / mapped, and the plain
//!    default decision lands on JSC too (KYVELIX-W295A: JavaScriptCore is
//!    the DEFAULT engine; QuickJS stays the always-built fallback).

#![cfg(feature = "backend-jsc")]

use jsrt::backends::jsc::JscEngine;
use jsrt::engine::{EngineFeature, JsContextHandle, JsEngine, JsError, RuntimeOptions};
use jsrt::selector::{
    BackendKind, BackendMap, BackendMapRule, BackendSelector, SelectionReason,
    SelectorConfigBuilder,
};

/// Build a fresh JSC context with the registry installed (CDP call order).
fn mk() -> Box<dyn JsContextHandle> {
    let engine = JscEngine::new().expect("JscEngine::new");
    let rt = engine
        .new_runtime(RuntimeOptions::default())
        .expect("new_runtime");
    let mut ctx = rt.new_context().expect("new_context");
    engine.create_web_api_registry().register_all(&mut *ctx);
    ctx
}

/// Eval `JSON.stringify(expr)` and return the parsed JSON value.
fn eval_json(ctx: &mut dyn JsContextHandle, expr: &str) -> serde_json::Value {
    let code = format!("JSON.stringify({expr})");
    let v = ctx
        .eval_and_run_jobs(&code, "t.js")
        .unwrap_or_else(|e| panic!("eval failed for `{expr}`: {e}"));
    let raw = v.to_json();
    let s = match raw.as_str() {
        Some(s) => s.to_string(),
        None => panic!("no JSON result for `{expr}`: {raw}"),
    };
    serde_json::from_str(&s).unwrap_or_else(|e| panic!("bad JSON for `{expr}`: {s} ({e})"))
}

/// Eval `String(expr)` and return the resulting JS string.
///
/// `String(...)` rather than `JSON.stringify(...)`: the latter turns
/// `undefined` into the *undefined value* (not a string at all) and
/// re-parsing its output through `serde_json` makes every primitive look
/// like JSON, so `1 + 1` would come back as a number. `String(...)` is
/// what "the string form of this expression" actually means.
fn eval_str(ctx: &mut dyn JsContextHandle, expr: &str) -> String {
    let code = format!("String({expr})");
    let v = ctx
        .eval_and_run_jobs(&code, "t.js")
        .unwrap_or_else(|e| panic!("eval failed for `{expr}`: {e}"));
    match v.to_json().as_str() {
        Some(s) => s.to_string(),
        None => panic!("expected string for `{expr}`: {}", v.to_json()),
    }
}

/// Eval code that must throw; return the error's `Display` string.
///
/// (`Result::expect_err` is not usable here: the `Ok` variant is a
/// `Box<dyn JsValueHandle>`, which is not `Debug`.)
fn eval_throws(ctx: &mut dyn JsContextHandle, code: &str) -> String {
    match ctx.eval_and_run_jobs(code, "t.js") {
        Ok(v) => panic!("expected throw, got: {}", v.to_json()),
        Err(e) => e.to_string(),
    }
}

/// Eval code that must throw; return the typed `JsError`.
fn eval_err(ctx: &mut dyn JsContextHandle, code: &str) -> JsError {
    match ctx.eval_and_run_jobs(code, "t.js") {
        Ok(v) => panic!("expected throw, got: {}", v.to_json()),
        Err(e) => e,
    }
}

// -------------------------------------------------------------------
// 1. The engine itself: real, initialized, correctly identified.
// -------------------------------------------------------------------

#[test]
fn jsc_engine_is_real_and_initialized() {
    let engine = JscEngine::new().expect("JscEngine::new");
    assert!(engine.is_initialized(), "the linked JSC must be initialized");
    assert_eq!(engine.name(), "jsc");
    assert!(
        JscEngine::unavailable_reason().contains("backend-jsc"),
        "reason must name the feature: {}",
        JscEngine::unavailable_reason()
    );

    // Capability table: JSC has BigInt + SharedArrayBuffer + TLA natively;
    // this backend does not wire WASM or the Node API through the seam.
    assert!(engine.supports(EngineFeature::BigInt));
    assert!(engine.supports(EngineFeature::SharedArrayBuffer));
    assert!(engine.supports(EngineFeature::TopLevelAwait));
    assert!(!engine.supports(EngineFeature::Wasm));
    assert!(!engine.supports(EngineFeature::NodeApi));
    assert!(!engine.supports(EngineFeature::Inspector));

    // The JSC C API has no bytecode serialization, so the prelude cache is a
    // source-only artifact (JSScriptRef/source fallback). KYVELIX-WKA37: the
    // cache gate no longer selects a *different install path* — with the gate
    // on (default) `compile_prelude` returns the shared compiled artifact, and
    // with `KYVELIX_PRELUDE_CACHE=0` it returns a source-backed artifact, so
    // both states install through the same watchdog-protected path (that
    // asymmetry was the WPT `Document-base-url-not-live` regression).
    let mut ctx = mk();
    let compiled = engine.compile_prelude(&mut *ctx, "var x = 1;", "p.js");
    assert!(
        compiled.is_some(),
        "compile_prelude must always return a prelude (source-backed when the cache is off)"
    );
}

#[test]
fn jsc_engine_creates_independent_contexts() {
    let engine = JscEngine::new().expect("JscEngine::new");
    let rt = engine.new_runtime(RuntimeOptions::default()).expect("rt");
    let mut a = rt.new_context().expect("ctx a");
    let mut b = rt.new_context().expect("ctx b");
    // A global set in one context is invisible in the other (each context
    // is its own context group).
    a.eval("var only_in_a = 41;", "a.js").expect("eval a");
    let v = b
        .eval("typeof only_in_a", "b.js")
        .expect("eval b");
    assert_eq!(v.to_display_string(), "undefined");
    // ...and the value really is there in its own context.
    let v = a.eval("only_in_a + 1", "a.js").expect("eval a2");
    assert_eq!(v.to_display_string(), "42");
}

// -------------------------------------------------------------------
// 2. Evaluation: primitives, objects, arrays.
// -------------------------------------------------------------------

#[test]
fn jsc_eval_primitives() {
    let mut ctx = mk();
    assert_eq!(eval_str(&mut *ctx, "1 + 1"), "2");
    assert_eq!(eval_str(&mut *ctx, "'a' + 'b'"), "ab");
    assert_eq!(eval_str(&mut *ctx, "true && false"), "false");
    assert_eq!(eval_str(&mut *ctx, "null"), "null");
    assert_eq!(eval_str(&mut *ctx, "undefined"), "undefined");
    assert_eq!(eval_str(&mut *ctx, "(12345678901234567890n).toString()"), "12345678901234567890");
}

#[test]
fn jsc_eval_objects_and_arrays() {
    let mut ctx = mk();
    let v = eval_json(&mut *ctx, "({a: 1, b: 'two', c: [3, 4], d: {e: true}})");
    assert_eq!(v["a"], serde_json::json!(1));
    assert_eq!(v["b"], serde_json::json!("two"));
    assert_eq!(v["c"], serde_json::json!([3, 4]));
    assert_eq!(v["d"]["e"], serde_json::json!(true));

    // Sparse / long arrays walk by index, not by property names.
    let v = eval_json(&mut *ctx, "[10, 20, 30]");
    assert_eq!(v, serde_json::json!([10, 20, 30]));
}

#[test]
fn jsc_value_type_tags_and_subtypes() {
    let mut ctx = mk();
    let cases = [
        ("undefined", "undefined", None),
        ("null", "object", Some("null")),
        ("true", "boolean", None),
        ("42", "number", None),
        ("'str'", "string", None),
        ("({})", "object", None),
        ("[]", "object", Some("array")),
        ("new Error('x')", "object", Some("error")),
        ("Promise.resolve(1)", "object", Some("promise")),
        ("new Date(0)", "object", Some("date")),
        ("/re/g", "object", Some("regexp")),
        ("new ArrayBuffer(8)", "object", Some("arraybuffer")),
        ("new Uint8Array(4)", "object", Some("typedarray")),
        // A function *declaration* completes to `undefined`; only the
        // expression form has the function as its value.
        ("(function f(){})", "function", None),
    ];
    for (expr, tag, subtype) in cases {
        let v = ctx.eval(expr, "t.js").unwrap_or_else(|e| panic!("eval `{expr}`: {e}"));
        assert_eq!(v.type_tag(), tag, "type_tag for `{expr}`");
        assert_eq!(v.subtype(), subtype, "subtype for `{expr}`");
    }
}

#[test]
fn jsc_to_remote_object_primitives() {
    let mut ctx = mk();
    let v = ctx.eval("42", "t.js").expect("eval");
    let ro = v.to_remote_object();
    assert_eq!(ro.object_type, "number");
    // KYVELIX-W360A: integral numbers serialize as JSON integers, exactly
    // like Chrome's CDP (`1`, not `1.0`) — the W359A WebDriver 404 root
    // cause was the old f64 encoding.
    assert_eq!(ro.value, Some(serde_json::json!(42)));
    assert!(ro.object_id.is_none());

    // Non-integral numbers keep the f64 encoding.
    let v = ctx.eval("1.5", "t.js").expect("eval");
    let ro = v.to_remote_object();
    assert_eq!(ro.value, Some(serde_json::json!(1.5)));

    // Integral doubles beyond i64 still round-trip as u64 integers.
    let v = ctx.eval("18446744073709549568", "t.js").expect("eval");
    let ro = v.to_remote_object();
    assert_eq!(ro.value, Some(serde_json::json!(18_446_744_073_709_549_568u64)));

    let v = ctx.eval("({})", "t.js").expect("eval");
    let ro = v.to_remote_object();
    assert_eq!(ro.object_type, "object");
    assert!(ro.description.is_some(), "objects carry a description");
}

// -------------------------------------------------------------------
// 3. Exceptions: JSC's own shape, mapped through the seam.
// -------------------------------------------------------------------

#[test]
fn jsc_exception_mapping() {
    let mut ctx = mk();
    // A JS `throw` surfaces as a typed exception with JSC's name/message.
    let err = eval_err(&mut *ctx, "throw new TypeError('bad thing')");
    match &err {
        JsError::Exception {
            name,
            message,
            stack,
            raw_stack,
        } => {
            assert_eq!(name, "TypeError");
            assert_eq!(message, "bad thing");
            assert!(!raw_stack.is_empty(), "JSC fills Error.stack");
            assert!(!stack.is_empty(), "stack parses into frames");
            // JSC's frame format is `funcName@url:line:column`.
            assert_eq!(stack[0].url, "t.js");
            assert_eq!(stack[0].line, 1);
        }
        other => panic!("expected JsError::Exception, got {other:?}"),
    }
    // The Display impl is the seam's own, not JSC's.
    assert!(err.to_string().contains("TypeError: bad thing"), "{err}");

    // A thrown primitive (no name/message/stack) still maps cleanly.
    let err = eval_err(&mut *ctx, "throw 42");
    match &err {
        JsError::Exception { name, message, .. } => {
            assert_eq!(name, "Error");
            assert_eq!(message, "42");
        }
        other => panic!("expected JsError::Exception, got {other:?}"),
    }

    // A ReferenceError from real engine behaviour (not an explicit throw).
    let err = eval_err(&mut *ctx, "nonexistentFn()");
    assert!(err.to_string().contains("ReferenceError"), "{err}");
}

#[test]
fn jsc_eval_with_timeout_interrupts_runaway_script() {
    let mut ctx = mk();
    let err = match ctx.eval_with_timeout(
        "while (true) {}",
        "loop.js",
        std::time::Duration::from_millis(150),
    ) {
        Ok(v) => panic!("an infinite loop must be interrupted, got {}", v.to_json()),
        Err(e) => e,
    };
    assert!(
        matches!(err, JsError::Timeout),
        "expected JsError::Timeout, got {err:?}"
    );
    // The context is still usable after the interrupt (no poisoned state).
    let v = ctx.eval("1 + 1", "after.js").expect("eval after timeout");
    assert_eq!(v.to_display_string(), "2");
}

#[test]
fn jsc_eval_with_timeout_allows_fast_scripts() {
    let mut ctx = mk();
    let v = ctx
        .eval_with_timeout("2 + 3", "fast.js", std::time::Duration::from_secs(5))
        .expect("a fast script must not time out");
    assert_eq!(v.to_display_string(), "5");
}

// -------------------------------------------------------------------
// 4. Host functions through the seam.
// -------------------------------------------------------------------

#[test]
fn jsc_register_fn_json_host_function() {
    let mut ctx = mk();
    ctx.register_fn(
        "__kyvelix_add",
        2,
        Box::new(|_ctx, args| {
            let a = args.first().and_then(|v| v.to_json().as_f64()).unwrap_or(0.0);
            let b = args.get(1).and_then(|v| v.to_json().as_f64()).unwrap_or(0.0);
            Ok(serde_json::json!(a + b))
        }),
    )
    .expect("register_fn");

    assert_eq!(eval_str(&mut *ctx, "__kyvelix_add(2, 3)"), "5");
    // The closure reads its arguments as numbers (`as_f64`), so
    // non-numeric arguments coerce to 0 rather than concatenating.
    assert_eq!(eval_str(&mut *ctx, "__kyvelix_add('a', 'b')"), "0");
    // The `length` property is batched and stamped at the next eval boundary
// (the first eval above already flushed it), so it reads back correctly.
    assert_eq!(eval_str(&mut *ctx, "__kyvelix_add.length"), "2");
}

#[test]
fn jsc_register_fn_can_raise_js_exception() {
    let mut ctx = mk();
    ctx.register_fn(
        "__kyvelix_boom",
        0,
        Box::new(|_ctx, _args| Err("host function refused".to_string())),
    )
    .expect("register_fn");
    let msg = eval_throws(&mut *ctx, "__kyvelix_boom()");
    assert!(msg.contains("host function refused"), "{msg}");
}

#[test]
fn jsc_register_fn_js_live_handoff() {
    let mut ctx = mk();
    // A live-JS host function: it hands a real JS object back to the page
    // (the cross-realm handoff primitive, readme.md §16).
    ctx.register_fn_js(
        "__kyvelix_make_point",
        2,
        Box::new(|ctx, args| {
            let x = args.first().and_then(|v| v.to_json().as_f64()).unwrap_or(0.0);
            let y = args.get(1).and_then(|v| v.to_json().as_f64()).unwrap_or(0.0);
            let code = format!("({{x: {x}, y: {y}}})");
            ctx.eval(&code, "handoff.js").map_err(|e| e.to_string())
        }),
    )
    .expect("register_fn_js");

    let v = eval_json(&mut *ctx, "__kyvelix_make_point(3, 4)");
    // The host closure formats the coordinates as JS number literals, so
    // `JSON.stringify` emits them as integers and the parsed JSON holds
    // `3`, not `3.0` (serde_json compares those as different numbers).
    assert_eq!(v["x"], serde_json::json!(3));
    assert_eq!(v["y"], serde_json::json!(4));
    // The returned value is a live JS object, not JSON text.
    assert_eq!(eval_str(&mut *ctx, "__kyvelix_make_point(3, 4).x + __kyvelix_make_point(3, 4).y"), "7");
}

// -------------------------------------------------------------------
// 5. Microtasks.
// -------------------------------------------------------------------

#[test]
fn jsc_run_jobs_drains_microtasks() {
    let mut ctx = mk();
    ctx.eval(
        "var seen = 'not-run'; Promise.resolve(1).then(function (v) { seen = 'run:' + v; });",
        "p.js",
    )
    .expect("eval");
    // JSC drains at API-call boundaries; `run_jobs` forces the boundary.
    let jobs = ctx.run_jobs().expect("run_jobs");
    // The C API exposes no job counter, so the count is documented as 0.
    assert_eq!(jobs, 0);
    assert_eq!(eval_str(&mut *ctx, "seen"), "run:1");
}

#[test]
fn jsc_eval_and_run_jobs_sees_promise_result() {
    let mut ctx = mk();
    let v = ctx
        .eval_and_run_jobs(
            "Promise.resolve('done').then(function (v) { return v + '!'; })",
            "p.js",
        )
        .expect("eval_and_run_jobs");
    // The promise itself is the completion value; its state is settled.
    assert_eq!(v.subtype(), Some("promise"));
}

// -------------------------------------------------------------------
// 6. GC, event loop, registry.
// -------------------------------------------------------------------

#[test]
fn jsc_gc_is_callable() {
    let mut ctx = mk();
    ctx.eval("var junk = []; for (var i = 0; i < 1000; i++) junk.push({i: i});", "j.js")
        .expect("eval");
    ctx.gc(); // must not crash or corrupt the context
    let v = ctx.eval("junk.length", "j.js").expect("eval after gc");
    assert_eq!(v.to_display_string(), "1000");
}

#[test]
fn jsc_event_loop_fires_timers() {
    let engine = JscEngine::new().expect("JscEngine::new");
    let mut event_loop = engine.create_event_loop();
    event_loop.schedule_timer(std::time::Duration::ZERO, Box::new(|| {}));
    assert!(event_loop.pump(), "a due timer must fire");
    assert!(!event_loop.pump(), "nothing left to fire");
}

#[test]
fn jsc_web_api_registry_is_engine_agnostic() {
    let engine = JscEngine::new().expect("JscEngine::new");
    let registry = engine.create_web_api_registry();
    assert!(registry.api_names().contains(&"console"));
    assert!(registry.api_names().contains(&"timers"));

    let mut ctx = mk();
    // The registry's host functions are reachable from JS.
    assert_eq!(eval_str(&mut *ctx, "typeof __kyvelix_console_log"), "function");
    assert_eq!(eval_str(&mut *ctx, "typeof __kyvelix_timer_now"), "function");
    // ...and work.
    let now = eval_json(&mut *ctx, "__kyvelix_timer_now()");
    assert!(now.as_f64().unwrap_or(0.0) > 1_600_000_000_000.0);
}

// -------------------------------------------------------------------
// 7. Selector wiring: JSC is the default engine (KYVELIX-W295A).
// -------------------------------------------------------------------

#[test]
fn jsc_selector_gate_available() {
    let selector = BackendSelector::new(SelectorConfigBuilder::new().build()).expect("selector");
    assert!(selector.available(BackendKind::QuickJS));
    assert!(
        selector.available(BackendKind::Jsc),
        "the linked system JavaScriptCore must make JSC available"
    );
}

#[test]
fn jsc_is_the_default_engine() {
    // KYVELIX-W295A (user directive 2026-12-11): JavaScriptCore is the
    // DEFAULT engine. This whole file is compiled out unless `backend-jsc`
    // is enabled, so on any build that runs it the plain default decision
    // — no force, no map rule — lands on JSC, and the handed-out engine is
    // the real JSC backend. QuickJS stays compiled in every build as the
    // fallback (asserted by `jsc_selector_gate_available`).
    let selector = BackendSelector::new(SelectorConfigBuilder::new().build()).expect("selector");
    assert_eq!(selector.default_backend(), BackendKind::Jsc);
    assert_eq!(
        selector.for_url("https://example.com/"),
        BackendKind::Jsc,
        "the default engine must be JSC"
    );
    let (decision, engine) = selector.select_for_url("https://example.com/");
    assert_eq!(decision.backend, BackendKind::Jsc);
    assert_eq!(decision.reason, SelectionReason::Default);
    assert_eq!(engine.name(), "jsc");
}

#[test]
fn jsc_forced_routes_to_jsc_engine() {
    let config = SelectorConfigBuilder::new()
        .force_backend(BackendKind::Jsc)
        .build();
    let selector = BackendSelector::new(config).expect("selector");
    assert!(selector.available(BackendKind::Jsc));
    let (kind, engine) = selector.select("https://example.com", "https://example.com/");
    assert_eq!(kind, BackendKind::Jsc);
    assert_eq!(engine.name(), "jsc");

    // A backend-map rule routes the same way (user-config selection).
    let config = SelectorConfigBuilder::new()
        .backend_map(BackendMap {
            rules: vec![BackendMapRule {
                pattern: "*.jsc.test".to_string(),
                backend: BackendKind::Jsc,
            }],
        })
        .build();
    let selector = BackendSelector::new(config).expect("selector");
    assert_eq!(selector.for_url("https://x.jsc.test/"), BackendKind::Jsc);
}

#[test]
fn jsc_backend_kind_roundtrip() {
    assert_eq!(BackendKind::Jsc.as_str(), "jsc");
    assert_eq!(BackendKind::from_str("jsc"), Some(BackendKind::Jsc));
    assert_eq!(BackendKind::from_str("JSC"), Some(BackendKind::Jsc));
    // JSON (backend map files) uses the lowercase name.
    let rule: BackendMapRule =
        serde_json::from_str(r#"{"pattern":"*.jsc.test","backend":"jsc"}"#).unwrap();
    assert_eq!(rule.backend, BackendKind::Jsc);
}

#[test]
fn jsc_other_backends_unaffected() {
    // Adding the Jsc variant must not change any other backend's gate.
    let selector = BackendSelector::new(SelectorConfigBuilder::new().build()).expect("selector");
    assert!(selector.available(BackendKind::QuickJS));
    assert_eq!(
        selector.available(BackendKind::V8),
        cfg!(feature = "backend-v8")
    );
    assert_eq!(
        selector.available(BackendKind::Node),
        cfg!(feature = "backend-node")
    );
    assert_eq!(
        selector.available(BackendKind::Bun),
        cfg!(feature = "backend-bun")
    );
    assert_eq!(
        selector.available(BackendKind::Aot),
        cfg!(feature = "backend-aot")
    );
}

// -------------------------------------------------------------------
// KYVELIX-W383A — process-wide shared context group (SHARED_GROUP)
// -------------------------------------------------------------------

/// Two runtimes (hence two tabs) share the process-wide `JSContextGroup`
/// by default, yet each global object, prototype and global lexical
/// binding must stay private to its own realm.
#[test]
fn w383a_shared_group_isolates_tabs_across_runtimes() {
    let engine = JscEngine::new().expect("JscEngine::new");
    let rt1 = engine.new_runtime(RuntimeOptions::default()).expect("rt1");
    let rt2 = engine.new_runtime(RuntimeOptions::default()).expect("rt2");
    let mut a = rt1.new_context().expect("ctx a");
    let mut b = rt2.new_context().expect("ctx b");

    a.eval(
        "globalThis.leakedGlobal = 42; let leakedLexical = 'a'; \
         Object.prototype.polluted = 'A'; Array.prototype.w383a = function(){ return 1; };",
        "a.js",
    )
    .expect("seed a");

    let seen = eval_str(
        &mut *b,
        "String(globalThis.leakedGlobal) + ',' + String(({}).polluted) + ',' + String([].w383a)",
    );
    assert_eq!(seen, "undefined,undefined,undefined");
    assert_eq!(eval_str(&mut *b, "typeof leakedLexical"), "undefined");

    // The other direction too, and both realms keep their own mutations.
    b.eval("globalThis.leakedGlobal = 'b'; Object.prototype.polluted = 'B';", "b.js")
        .expect("seed b");
    assert_eq!(eval_str(&mut *a, "String(leakedGlobal) + ',' + ({}.polluted)"), "42,A");
    assert_eq!(eval_str(&mut *b, "String(leakedGlobal) + ',' + ({}.polluted)"), "b,B");
    assert_eq!(eval_str(&mut *a, "String(leakedLexical)"), "a");

    // Closing one tab and force-collecting must not disturb its sibling.
    drop(a);
    b.gc();
    assert_eq!(eval_str(&mut *b, "String(leakedGlobal) + ',' + ({}.polluted)"), "b,B");
    let mut c = rt1.new_context().expect("ctx c");
    assert_eq!(eval_str(&mut *c, "typeof leakedGlobal + ',' + typeof leakedLexical"), "undefined,undefined");
}

/// The execution-time limit is per *group* in the JSC C API, so with a
/// shared group a timeout on one tab must be refcounted and routed by
/// context: the sibling tab keeps running and the timed-out tab recovers.
#[test]
fn w383a_shared_group_timeout_is_per_context() {
    let engine = JscEngine::new().expect("JscEngine::new");
    let rt1 = engine.new_runtime(RuntimeOptions::default()).expect("rt1");
    let rt2 = engine.new_runtime(RuntimeOptions::default()).expect("rt2");
    let mut a = rt1.new_context().expect("ctx a");
    let mut b = rt2.new_context().expect("ctx b");

    let err = match a.eval_with_timeout(
        "while (true) {}",
        "loop.js",
        std::time::Duration::from_millis(100),
    ) {
        Ok(v) => panic!("must time out, got {}", v.to_json()),
        Err(e) => e,
    };
    assert!(matches!(err, JsError::Timeout), "expected Timeout, got {err:?}");
    assert_eq!(eval_str(&mut *b, "6 * 7"), "42");
    assert_eq!(eval_str(&mut *a, "1 + 2"), "3");
    // A quick script with a deadline on the sibling must survive too.
    let v = b
        .eval_with_timeout("40 + 2", "fast.js", std::time::Duration::from_secs(5))
        .expect("fast script");
    assert_eq!(v.to_display_string(), "42");
}

/// KYVELIX-W383A: a poisoned source-only disk blob (bytecode_len == 0,
/// source absent) must be rejected and evicted, never loaded into the
/// memory cache and evaluated as an empty script; the real source must be
/// compiled eagerly and run, and no new source-only blob may be written.
#[test]
fn w383a_poisoned_source_only_disk_blob_misses_and_eager_falls_back() {
    use jsrt::backends::jsc::JscPreludeCache;
    use jsrt::engine::PreludeKey;

    let source = "globalThis.__w383a_poison_probe = (globalThis.__w383a_poison_probe || 0) + 1;";
    let key = PreludeKey::of(source);
    let filename = "dom-prelude.js";
    let dir = std::env::temp_dir().join(format!("kyvelix-w383a-poison-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir temp cache");

    let poison = || {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"KYAOT\x01\x00\x00");
        buf.extend_from_slice(&key.hash);
        buf.extend_from_slice(&key.source_len.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes()); // bytecode_len = 0 (poison)
        buf.extend_from_slice(&0xcbf2_9ce4_8422_2325u64.to_le_bytes()); // FNV of empty bytes
        buf.extend_from_slice(&(filename.len() as u32).to_le_bytes());
        buf.extend_from_slice(filename.as_bytes());
        buf
    };
    let path = dir.join(format!(
        "prelude-blob-{}-{}.kyaot",
        key.hex(),
        key.source_len
    ));

    let cache = JscPreludeCache::with_disk_dir(Some(dir.clone()));
    std::fs::write(&path, poison()).expect("write poison blob 1");
    assert!(cache.lookup(source).is_none(), "poisoned blob must be a cache miss");
    assert!(!path.exists(), "poisoned blob must be evicted on load");

    // Recreate the poison and go through the full compile/install path:
    // get_or_compile must compile the real source (not return the poison),
    // and must not write a fresh source-only blob.
    std::fs::write(&path, poison()).expect("write poison blob 2");
    let rt = jsrt::backends::jsc::JscRuntime::new();
    let mut ctx = rt.new_context_concrete().expect("ctx");
    let compiled = cache
        .get_or_compile(&ctx, source, filename)
        .expect("eager compile fallback");
    assert!(!path.exists(), "corrupt blob must be evicted, no source-only rewrite");
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        0,
        "no source-only disk blob may be written when bytecode is empty"
    );
    compiled.install(&ctx).expect("install eager fallback");
    let v = ctx
        .eval("String(globalThis.__w383a_poison_probe)", "probe.js")
        .expect("eval probe");
    assert_eq!(v.to_display_string(), "1", "prelude source must actually run");

    // A direct empty-source bytecode blob must error, never evaluate "".
    let empty = jsrt::backends::jsc::JscPreludeBytecode::from_bytes(
        PreludeKey::of("globalThis.__w383a_never_empty = 1;"),
        vec![1, 2, 3],
        "dom-prelude.js",
        String::new(),
    );
    assert!(empty.install(&ctx).is_err(), "empty-source prelude must fail loudly");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Concurrent tabs on separate threads sharing the process-wide group must
/// not race, corrupt state, or leak globals into one another.
#[test]
fn w383a_shared_group_concurrent_tabs() {
    let handles: Vec<_> = (0..4)
        .map(|tid| {
            std::thread::spawn(move || {
                let engine = JscEngine::new().expect("engine");
                let rt = engine.new_runtime(RuntimeOptions::default()).expect("rt");
                let mut ctx = rt.new_context().expect("ctx");
                ctx.eval(&format!("globalThis.tid = {tid};"), "init.js")
                    .expect("init");
                for i in 0..200 {
                    let out = eval_str(
                        &mut *ctx,
                        &format!("tid + ':' + (() => {{ let s=0; for (let j=0;j<50;j++) s+=j; return s; }})()"),
                    );
                    assert_eq!(out, format!("{tid}:1225"));
                    // Mutate a realm prototype and observe it locally.
                    ctx.eval(&format!("Array.prototype.k = {i};"), "k.js")
                        .expect("k");
                    assert_eq!(eval_str(&mut *ctx, "[].k"), i.to_string());
                }
                assert_eq!(eval_str(&mut *ctx, "String(tid)"), tid.to_string());
            })
        })
        .collect();
    for h in handles {
        h.join().expect("tab thread panicked");
    }
}
/// KYVELIX-W669A: the `returnByValue` payload (`JsValueHandle::to_json`) must
/// serialize objects/arrays recursively with the SAME shape the QuickJS
/// backend produces — this is what the CDP evaluate arm now always reads.
/// W664A §5(f): JSC `Runtime.evaluate` dropped `value` for object results.
#[test]
fn w669a_by_value_json_shapes() {
    use serde_json::json;
    let mut ctx = mk();
    fn raw(ctx: &mut dyn JsContextHandle, expr: &str) -> serde_json::Value {
        ctx.eval_and_run_jobs(expr, "w669a.js")
            .unwrap_or_else(|e| panic!("eval `{expr}`: {e}"))
            .to_json()
    }

    // Plain object / array / nested (identical to the QuickJS shape).
    assert_eq!(raw(&mut *ctx, "({a:1,b:'x'})"), json!({"a":1,"b":"x"}));
    assert_eq!(raw(&mut *ctx, "[1,2,3]"), json!([1,2,3]));
    assert_eq!(
        raw(&mut *ctx, "({a:{b:[1,{c:2}]}})"),
        json!({"a":{"b":[1,{"c":2}]}})
    );

    // Primitives / null / undefined are unchanged.
    assert_eq!(raw(&mut *ctx, "1+1"), json!(2));
    assert_eq!(raw(&mut *ctx, "'s'"), json!("s"));
    assert_eq!(raw(&mut *ctx, "true"), json!(true));
    assert_eq!(raw(&mut *ctx, "null"), serde_json::Value::Null);
    assert_eq!(raw(&mut *ctx, "undefined"), json!({"type":"undefined"}));

    // Date / Map have no own enumerable data properties → `{}` on both
    // backends (the engines' parity contract, not V8's Date ISO form).
    assert_eq!(raw(&mut *ctx, "new Date(0)"), json!({}));
    assert_eq!(raw(&mut *ctx, "new Map([['a',1]])"), json!({}));

    // A cycle is a tagged marker (no hang, no infinite recursion).
    assert_eq!(
        raw(&mut *ctx, "(()=>{const a={};a.self=a;return a;})()"),
        json!({"self":{"type":"object","circular":true}})
    );

    // Depth is bounded at 4 (QuickJS `MAX_JSON_DEPTH` parity).
    let deep = raw(
        &mut *ctx,
        "(()=>{let o={v:1};for(let i=0;i<8;i++)o={n:o};return o;})()",
    );
    assert!(
        deep.to_string().contains("depth_limited"),
        "depth bound must engage: {deep}"
    );

    // Element count is bounded at 10_000 (QuickJS parity).
    let arr = raw(&mut *ctx, "new Array(20000).fill(0)");
    assert_eq!(
        arr.as_array().map(Vec::len),
        Some(10_000),
        "array serialization must cap at 10_000 elements"
    );
}
