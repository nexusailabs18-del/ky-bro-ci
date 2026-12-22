//! TypedArray `filter` species-`set` leak regression (agent D2).
//!
//! Root cause (wave-11): in the vendored QuickJS-NG `js_array_every`, the
//! `special_filter | special_TA` path species-creates the result TypedArray
//! in a block-scoped `JSValue arr` declared inside the `done:` block. When
//! the final `arr.set(ret)` conversion throws (kept values read back
//! `undefined` after a mid-iteration detach/resize), `goto exception`
//! cannot free `arr` — one refcount-1 TypedArray leaks per trigger.
//! `JS_RunGC` cannot collect it (not a cycle), so `JS_FreeRuntime`'s
//! `assert(list_empty(&rt->gc_obj_list))` aborts the process at teardown.
//!
//! Corpus leakers: test/built-ins/TypedArray/prototype/filter/BigInt/
//! callbackfn-detachbuffer-kept-undefined.js and
//! callbackfn-shrink-kept-undefined.js.
//!
//! The fix hoists `arr` to function scope (initialized `JS_UNDEFINED`,
//! freed on the exception path). These tests fire the exact trigger 1000×
//! on ONE runtime+context and then tear the runtime down: before the fix
//! the process SIGABRTs inside `JS_FreeRuntime`.
//!
//! Note: the detach variant must use `JS_DetachArrayBuffer` (jsrt's
//! `Context::detach_array_buffer`, the Test262 `$262.detachArrayBuffer`
//! hook) — `ArrayBuffer.prototype.transfer()` in this QuickJS-NG build
//! leaves viewing TypedArrays' cached length/pointer stale, so reads keep
//! returning the old values instead of `undefined`.

use jsrt::{Context, Runtime};

/// Minimal repro (3 lines + host hook): BigInt TA + mid-iteration detach +
/// every value kept + the final species `set` conversion throwing on
/// `undefined`. Mirrors the corpus file
/// `callbackfn-detachbuffer-kept-undefined.js`.
const DETACH_REPRO: &str = r#"
var sample = new BigInt64Array([1n, 2n, 3n]);
sample.filter(function (value, index, array) {
    if (index === 0) {
        __detach_buffer(sample.buffer);
    }
    return true;
});
"#;

/// Shrink variant: resizable ArrayBuffer shrunk mid-iteration; indices 1,2
/// read back `undefined` and the final species `set` throws the same way.
/// Mirrors the corpus file `callbackfn-shrink-kept-undefined.js`.
const SHRINK_REPRO: &str = r#"
var buffer = new ArrayBuffer(24, { maxByteLength: 24 });
var sample = new BigInt64Array(buffer);
sample[0] = 1n;
sample[1] = 2n;
sample[2] = 3n;
sample.filter(function (value, index, array) {
    if (index === 0) {
        buffer.resize(8);
    }
    return true;
});
"#;

const ITERATIONS: usize = 1000;
const GC_EVERY: usize = 100;

fn rt_ctx() -> (Runtime, Context) {
    let rt = Runtime::new().unwrap();
    let ctx = rt.new_context().unwrap();
    (rt, ctx)
}

/// Install the `__detach_buffer(buf)` host hook (jsrt's Test262
/// `$262.detachArrayBuffer` equivalent) on `ctx`.
fn install_detach_hook(ctx: &mut Context) {
    ctx.register_fn("__detach_buffer", 1, |ctx, args| {
        ctx.detach_array_buffer(&args[0]);
        Ok(serde_json::Value::Null)
    })
    .expect("register __detach_buffer");
}

/// Every trigger must throw a TypeError from the species `set` conversion —
/// that is the leak path (a filter that did not throw would not leak `arr`).
fn assert_typeerror(ctx: &mut Context, code: &str, what: &str) {
    match ctx.eval_value(code, "ta-filter-leak.js") {
        Ok(_) => panic!("{what}: filter must throw (leak path not exercised)"),
        Err(err) => assert_eq!(
            err.name, "TypeError",
            "{what}: expected TypeError from the species set conversion, got {}: {}",
            err.name, err.message
        ),
    }
}

// -------------------------------------------------------------------
// (a) Detach variant: the minimal repro, 1000× on ONE runtime+context,
//     gc() periodically, then drop context AND runtime. Before the fix
//     this SIGABRTs at JS_FreeRuntime (gc_obj_list assert).
// -------------------------------------------------------------------

#[test]
fn ta_filter_detach_leak_does_not_poison_runtime() {
    let (rt, mut ctx) = rt_ctx();
    install_detach_hook(&mut ctx);
    for i in 0..ITERATIONS {
        assert_typeerror(&mut ctx, DETACH_REPRO, "detach repro");
        if i % GC_EVERY == GC_EVERY - 1 {
            ctx.gc();
        }
    }
    ctx.gc();
    // The context is still healthy after 1000 trigger-and-recover cycles.
    let v = ctx
        .eval_value("1 + 1", "post.js")
        .expect("context healthy after leak repro loop");
    assert_eq!(v.to_display_string(), "2");
    // KYVELIX-W272A: release the JS handle before the context.
    drop(v);
    // Teardown: Context drops first (JS_FreeContext), then Runtime
    // (JS_FreeRuntime). Before the fix, JS_FreeRuntime aborted here.
    drop(ctx);
    drop(rt);
}

// -------------------------------------------------------------------
// (b) Shrink variant: resize mid-iteration, same leak path.
// -------------------------------------------------------------------

#[test]
fn ta_filter_shrink_leak_does_not_poison_runtime() {
    let (rt, mut ctx) = rt_ctx();
    for i in 0..ITERATIONS {
        assert_typeerror(&mut ctx, SHRINK_REPRO, "shrink repro");
        if i % GC_EVERY == GC_EVERY - 1 {
            ctx.gc();
        }
    }
    ctx.gc();
    let v = ctx
        .eval_value("1 + 1", "post.js")
        .expect("context healthy after shrink repro loop");
    assert_eq!(v.to_display_string(), "2");
    // KYVELIX-W272A: release the JS handle before the context.
    drop(v);
    drop(ctx);
    drop(rt);
}

// -------------------------------------------------------------------
// (c) Sanity: normal TA filter still returns correct results (values
//     preserved, species respected); plain Array.filter unaffected.
// -------------------------------------------------------------------

#[test]
fn ta_filter_normal_results_preserved() {
    let (_rt, mut ctx) = rt_ctx();

    // BigInt64Array filter: values preserved, result is a BigInt64Array.
    let v = ctx
        .eval_value(
            "var r = new BigInt64Array([1n, 2n, 3n]).filter(function (v) { return v !== 2n; }); \
             [r instanceof BigInt64Array, r.length, String(r[0]), String(r[1])].join(',')",
            "sanity.js",
        )
        .expect("bigint filter");
    assert_eq!(v.to_display_string(), "true,2,1,3");

    // Symbol.species respected: the result is an instance of the subclass.
    let v = ctx
        .eval_value(
            "class MyTA extends BigInt64Array { static get [Symbol.species]() { return MyTA; } } \
             var r = new MyTA([1n, 2n, 3n]).filter(function (v) { return v > 1n; }); \
             [r instanceof MyTA, r.length, String(r[0]), String(r[1])].join(',')",
            "sanity.js",
        )
        .expect("species filter");
    assert_eq!(v.to_display_string(), "true,2,2,3");

    // Float64Array filter (non-BigInt element conversion).
    let v = ctx
        .eval_value(
            "var r = new Float64Array([1.5, 2.5, 3.5]).filter(function (v) { return v > 2; }); \
             [r instanceof Float64Array, r.length, r[0], r[1]].join(',')",
            "sanity.js",
        )
        .expect("float filter");
    assert_eq!(v.to_display_string(), "true,2,2.5,3.5");

    // Plain Array.filter is unaffected by the TypedArray path.
    let v = ctx
        .eval_value(
            "[1, 2, 3, 4].filter(function (v) { return v % 2 === 0; }).join(',')",
            "sanity.js",
        )
        .expect("array filter");
    assert_eq!(v.to_display_string(), "2,4");
}
