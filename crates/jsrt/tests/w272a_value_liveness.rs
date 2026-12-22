//! KYVELIX-W272A — debug-only `JsValue`/`Context` generation guard.
//!
//! W269A found a deterministic SIGSEGV when a `JsValue` is dropped after
//! its `Context`: `JS_FreeValue` runs drop glue against a freed QuickJS
//! heap — silent on a fresh process, fatal after heap churn. The guard
//! makes that misuse panic deterministically in debug builds. Release
//! builds carry no check (zero cost), so this suite is debug-only.

#![cfg(debug_assertions)]

use jsrt::Runtime;

/// The guard fires when a value outlives its context — the W269A
/// use-after-free, converted from a silent heisenbug into a clear panic.
///
/// The panic is caught rather than propagated: the guard fires BEFORE
/// `JS_FreeValue`, so the object stays allocated on the runtime's
/// `gc_obj_list`, and a normal `Runtime` teardown would trip
/// `JS_FreeRuntime`'s `list_empty(&rt->gc_obj_list)` assertion. The
/// leaked value is precisely what this test proves, so the runtime is
/// deliberately forgotten (the process exits right after; the OS
/// reclaims it).
#[test]
fn w272a_guard_fires_when_a_value_outlives_its_context() {
    let rt = Runtime::new().expect("runtime");
    let mut ctx = rt.new_context().expect("context");
    // An OBJECT value: `JS_FreeValue` on it after the context dies is the
    // W269A crash (an int value would be a silent no-op).
    let v = ctx
        .eval_value("({ tag: 'w272a' })", "w272a.js")
        .expect("eval");
    // The context dies first; dropping `v` must panic BEFORE `JS_FreeValue`
    // touches the freed heap.
    drop(ctx);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(v)));
    let payload = caught.expect_err("dropping a value after its context must panic");
    let msg = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or_default();
    assert!(
        msg.contains("KYVELIX-W272A"),
        "unexpected panic payload: {msg}"
    );
    // See the doc comment: the guard panicked before the free, so the
    // runtime cannot be torn down cleanly — leak it on purpose.
    std::mem::forget(rt);
}

/// The guard stays silent on the legal pattern: values (and clones) are
/// released before their context, and the runtime outlives both.
#[test]
fn w272a_values_released_before_their_context_stay_silent() {
    let rt = Runtime::new().expect("runtime");
    let mut ctx = rt.new_context().expect("context");
    let v = ctx.eval_value("({ ok: true })", "w272a.js").expect("eval");
    let cloned = v.clone();
    assert_eq!(cloned.to_json(), serde_json::json!({ "ok": true }));
    drop(cloned);
    drop(v);
    drop(ctx);
    // The runtime survives its contexts and still serves new ones.
    let mut next = rt.new_context().expect("context");
    let out = next.eval("1 + 1", "w272a.js").result.expect("eval");
    assert_eq!(out.value, Some(serde_json::json!(2)));
}

/// Context churn (the soak shape) with strict value-before-context
/// discipline never trips the guard — no false positives across
/// generations, including address reuse of the native context pointer.
#[test]
fn w272a_context_churn_with_discipline_stays_silent() {
    let rt = Runtime::new().expect("runtime");
    for i in 0..50 {
        let mut ctx = rt.new_context().expect("context");
        let v = ctx
            .eval_value(&format!("({{\"i\": {i}}})"), "w272a.js")
            .expect("eval");
        assert_eq!(v.to_json(), serde_json::json!({ "i": i }));
        drop(v);
        drop(ctx);
    }
    let mut last = rt.new_context().expect("context");
    let out = last.eval("'alive'", "w272a.js").result.expect("eval");
    assert_eq!(out.value, Some(serde_json::json!("alive")));
}