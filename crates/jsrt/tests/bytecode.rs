//! Bytecode eval (wave-62): source-eval vs `eval_bytecode` round-trip,
//! the error path, the engine-seam entry points, and the GC knobs.

use jsrt::engine::{JsContextHandle, JsEngine};
use jsrt::backends::quickjs::QuickJsEngine;
use jsrt::{Runtime, gc};
use serde_json::json;

/// A script with a return value AND an observable side effect, so the
/// round-trip can be checked on both axes.
const PROBE: &str = "globalThis.__bc = { n: 41 };\
                     globalThis.__bc.n += 1;\
                     globalThis.__bc.n * 2";

fn side_effect(ctx: &mut jsrt::Context) -> serde_json::Value {
    ctx.eval_value("JSON.stringify(globalThis.__bc)", "check.js")
        .expect("side-effect read")
        .to_json()
}

#[test]
fn bytecode_round_trip_matches_source_eval() {
    let rt = Runtime::new().unwrap();

    // Reference: plain source eval in its own context.
    let mut reference = rt.new_context().unwrap();
    let expected = reference.eval_value(PROBE, "probe.js").unwrap().to_json();
    let expected_side = side_effect(&mut reference);

    // Bytecode path: compile in one context, run in another.
    let mut compiler = rt.new_context().unwrap();
    let bytecode = compiler.compile_bytecode(PROBE, "probe.js").unwrap();
    assert!(!bytecode.is_empty(), "JS_WriteObject produced no bytes");
    drop(compiler);

    let mut ctx = rt.new_context().unwrap();
    let got = ctx.eval_bytecode(&bytecode, "probe.js").unwrap();
    assert_eq!(got.to_json(), expected, "bytecode result differs from source eval");
    assert_eq!(got.to_json(), json!(84));
    assert_eq!(side_effect(&mut ctx), expected_side, "bytecode side effects differ");

    // The same blob is reusable across contexts (the prelude-cache shape).
    let mut second = rt.new_context().unwrap();
    let again = second.eval_bytecode(&bytecode, "probe.js").unwrap();
    assert_eq!(again.to_json(), expected);
    assert_eq!(side_effect(&mut second), expected_side);
}

#[test]
fn bytecode_round_trip_preserves_stack_trace_filename() {
    // The filename baked in at compile time must survive serialization:
    // CDP exceptionDetails depend on it.
    let rt = Runtime::new().unwrap();
    let source = "function boom() { throw new RangeError('nope'); }\nboom();";
    let mut compiler = rt.new_context().unwrap();
    let bytecode = compiler.compile_bytecode(source, "throw.js").unwrap();
    drop(compiler);

    let mut ctx = rt.new_context().unwrap();
    let err = ctx.eval_bytecode(&bytecode, "throw.js").unwrap_err();
    assert_eq!(err.name, "RangeError");
    assert_eq!(err.message, "nope");
    assert!(
        err.stack
            .iter()
            .any(|f| f.function_name.as_deref() == Some("boom") && f.url == "throw.js"),
        "stack: {:?}",
        err.stack
    );
}

#[test]
fn eval_bytecode_rejects_invalid_blobs_and_stays_usable() {
    let rt = Runtime::new().unwrap();
    let mut ctx = rt.new_context().unwrap();

    // Garbage and empty input must fail closed, never abort.
    let err = ctx.eval_bytecode(b"this is not quickjs bytecode", "bad.bc").unwrap_err();
    assert!(!err.message.is_empty(), "error should carry a reason: {err:?}");
    assert!(ctx.eval_bytecode(&[], "empty.bc").is_err(), "empty blob must fail");

    // A truncated real blob must also fail closed.
    let mut compiler = rt.new_context().unwrap();
    let bytecode = compiler.compile_bytecode("globalThis.__t = 1;", "t.js").unwrap();
    drop(compiler);
    assert!(ctx.eval_bytecode(&bytecode[..bytecode.len() / 2], "t.js").is_err());

    // The context is unharmed by the failed reads.
    let v = ctx.eval_value("1 + 1", "check.js").unwrap();
    assert_eq!(v.to_json(), json!(2));
}

#[test]
fn eval_bytecode_through_the_engine_seam() {
    // The engine-agnostic path a CDP-style caller uses: engine trait for
    // runtime creation, context trait for eval, no QuickJS type in sight.
    // Bytecode is runtime-independent, so the compiler context can come
    // from a plain `Runtime` (the only place `compile_bytecode` lives).
    let engine = QuickJsEngine;
    let rt = engine
        .new_runtime(jsrt::engine::RuntimeOptions::default())
        .unwrap();
    let mut ctx = rt.new_context().unwrap();
    let qrt = Runtime::new().unwrap();
    let mut compiler = qrt.new_context().unwrap();
    let bytecode = compiler
        .compile_bytecode("globalThis.__seam = 'ok'; globalThis.__seam", "seam.js")
        .unwrap();
    drop(compiler);

    // Context-level entry point.
    let out = ctx.eval_bytecode(&bytecode, "seam.js").unwrap();
    assert_eq!(out.to_display_string(), "ok");

    // Engine-level sibling of `compile_prelude` (same trait, same shape).
    let out = engine.eval_bytecode(&mut *ctx, &bytecode, "seam.js").unwrap();
    assert_eq!(out.to_display_string(), "ok");
}

#[test]
fn gc_teardown_pass_keeps_runtimes_healthy() {
    // Default ON: one JS_RunGC per context drop. Churn short-lived
    // contexts the way page navigation does, then prove the runtime (and
    // the next context) still work.
    if std::env::var_os("KYVELIX_GC_ON_DROP").is_none() {
        assert!(gc::run_gc_on_drop(), "teardown GC should be on by default");
    }
    let rt = Runtime::new().unwrap();
    for _ in 0..50 {
        let mut ctx = rt.new_context().unwrap();
        // Garbage plus unreachable cycles — what a parse leaves behind.
        let out = ctx
            .eval_value(
                "(function () { var keep = [];\
                 for (var i = 0; i < 200; i++) { var o = { i: i }; o.self = o; keep.push(o); }\
                 return keep.length; })()",
                "page.js",
            )
            .unwrap();
        assert_eq!(out.to_json(), json!(200));
        // KYVELIX-W272A: release the JS handle before the context — a
        // `JsValue` must not outlive its `Context` (the debug guard fires).
        drop(out);
        drop(ctx); // runs the teardown GC (unless opted out)
    }
    let mut ctx = rt.new_context().unwrap();
    let v = ctx.eval_value("40 + 2", "check.js").unwrap();
    assert_eq!(v.to_json(), json!(42));
}

#[test]
fn gc_env_knobs_apply_to_new_runtimes() {
    // The runtime-level knobs are read at runtime creation; verify they
    // reach the engine and that the engine default (gc::DEFAULT_GC_THRESHOLD,
    // 1 MiB — NOT QuickJS's 256 KiB shell default) stands when unset.
    let baseline = Runtime::new().unwrap();
    assert_eq!(baseline.gc_threshold(), gc::DEFAULT_GC_THRESHOLD);
    drop(baseline);

    std::env::set_var("KYVELIX_GC_THRESHOLD", "4194304");
    std::env::set_var("KYVELIX_GC_MEM_LIMIT", "16777216");
    let rt = Runtime::new().unwrap();
    assert_eq!(rt.gc_threshold(), 4 * 1024 * 1024);
    let mut usage = jsrt::ffi::JSMemoryUsage::default();
    // SAFETY: `rt` is live and `usage` is a valid out-pointer.
    unsafe { jsrt::ffi::JS_ComputeMemoryUsage(rt.raw_rt(), &mut usage) };
    assert_eq!(usage.malloc_limit, 16 * 1024 * 1024);
    // The runtime still evaluates under the tighter cap.
    let mut ctx = rt.new_context().unwrap();
    assert_eq!(ctx.eval_value("6 * 7", "check.js").unwrap().to_json(), json!(42));
    drop(rt);

    std::env::remove_var("KYVELIX_GC_THRESHOLD");
    std::env::remove_var("KYVELIX_GC_MEM_LIMIT");
    let after = Runtime::new().unwrap();
    assert_eq!(after.gc_threshold(), gc::DEFAULT_GC_THRESHOLD);
}
