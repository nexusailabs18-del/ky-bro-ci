//! jsrt integration tests (M3 gate coverage).

use jsrt::{RemoteObject, Runtime, runtime::RuntimeOptions};
use serde_json::json;

fn rt_ctx() -> (Runtime, jsrt::Context) {
    let rt = Runtime::new().unwrap();
    let ctx = rt.new_context().unwrap();
    (rt, ctx)
}

fn ok(out: jsrt::EvalOutcome) -> RemoteObject {
    out.result.expect("eval should succeed")
}

#[test]
fn eval_arithmetic_and_strings() {
    let (_rt, mut ctx) = rt_ctx();

    let r = ok(ctx.eval("6 * 7", "t.js"));
    assert_eq!(r.object_type, "number");
    assert_eq!(r.value, Some(json!(42)));

    let r = ok(ctx.eval("'hello' + ' ' + 'world'", "t.js"));
    assert_eq!(r.object_type, "string");
    assert_eq!(r.value, Some(json!("hello world")));

    let r = ok(ctx.eval("true && false", "t.js"));
    assert_eq!(r.object_type, "boolean");
    assert_eq!(r.value, Some(json!(false)));

    let r = ok(ctx.eval("3.5 * 2", "t.js"));
    assert_eq!(r.value, Some(json!(7.0)));
}

#[test]
fn eval_objects_to_remote_object() {
    let (_rt, mut ctx) = rt_ctx();

    let r = ok(ctx.eval("({a: 1, b: 'x', c: [1,2,3], d: {e: true}})", "t.js"));
    assert_eq!(r.object_type, "object");
    let v = r.value.unwrap();
    assert_eq!(v["a"], json!(1));
    assert_eq!(v["b"], json!("x"));
    assert_eq!(v["c"], json!([1, 2, 3]));
    assert_eq!(v["d"]["e"], json!(true));

    let r = ok(ctx.eval("[1, 'two', null]", "t.js"));
    assert_eq!(r.object_type, "object");
    assert_eq!(r.subtype.as_deref(), Some("array"));
    assert_eq!(r.value.unwrap(), json!([1, "two", null]));

    let r = ok(ctx.eval("null", "t.js"));
    assert_eq!(r.subtype.as_deref(), Some("null"));

    let r = ok(ctx.eval("undefined", "t.js"));
    assert_eq!(r.object_type, "undefined");

    let r = ok(ctx.eval("function foo(){}; foo", "t.js"));
    assert_eq!(r.object_type, "function");
    assert!(r.description.unwrap().contains("foo"));

    // Cycle guard: must not recurse forever.
    let r = ok(ctx.eval("const o = {}; o.self = o; o", "t.js"));
    let v = r.value.unwrap();
    assert_eq!(v["self"]["circular"], json!(true));

    // Symbol + bigint tagged, not crashing.
    let r = ok(ctx.eval("Symbol('s')", "t.js"));
    assert_eq!(r.object_type, "symbol");
    let r = ok(ctx.eval("123n", "t.js"));
    assert_eq!(r.object_type, "bigint");
}

#[test]
fn syntax_error_has_line_numbers() {
    let (_rt, mut ctx) = rt_ctx();
    let err = ctx.eval("var x = 1;\nvar y = ;\n", "bad.js").result.unwrap_err();
    assert_eq!(err.name, "SyntaxError");
    assert!(
        err.stack.iter().any(|f| f.url == "bad.js" && f.line == 2),
        "expected frame at bad.js:2, got {:?}",
        err.stack
    );
}

#[test]
fn uncaught_throw_reports_name_message_stack() {
    let (_rt, mut ctx) = rt_ctx();
    let code = "function boom() { throw new RangeError('nope'); }\nboom();";
    let err = ctx.eval(code, "throw.js").result.unwrap_err();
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
fn promise_jobs_drain() {
    let (_rt, mut ctx) = rt_ctx();
    // Microtask runs only when jobs are pumped.
    ok(ctx.eval(
        "globalThis.__seen = 0; Promise.resolve(42).then(v => { globalThis.__seen = v; });",
        "p.js",
    ));
    let r = ok(ctx.eval("globalThis.__seen", "p.js"));
    assert_eq!(r.value, Some(json!(0)));
    let n = ctx.run_jobs().unwrap();
    assert!(n >= 1);
    let r = ok(ctx.eval("globalThis.__seen", "p.js"));
    assert_eq!(r.value, Some(json!(42)));

    // Chained promises fully drain in one run_jobs call.
    ok(ctx.eval(
        "globalThis.__chain = ''; \
         Promise.resolve().then(() => { __chain += 'a'; }).then(() => { __chain += 'b'; })\
                           .then(() => { __chain += 'c'; });",
        "p.js",
    ));
    ctx.run_jobs().unwrap();
    let r = ok(ctx.eval("globalThis.__chain", "p.js"));
    assert_eq!(r.value, Some(json!("abc")));
}

#[test]
fn memory_limit_trips_with_error_not_abort() {
    let rt = Runtime::with_options(RuntimeOptions {
        memory_limit: 8 * 1024 * 1024,
        ..Default::default()
    })
    .unwrap();
    let mut ctx = rt.new_context().unwrap();
    // Allocate ~256 MiB of strings — must throw, never abort/OOM-kill.
    let out = ctx.eval(
        "let s = 'x'.repeat(1 << 20); \
         for (let i = 0; i < 8; i++) s = s + s; \
         s.length",
        "oom.js",
    );
    let err = out.result.unwrap_err();
    assert!(
        err.message.contains("out of memory") || err.name == "InternalError",
        "unexpected: {err:?}"
    );
    // Engine still usable after the trip.
    let r = ok(ctx.eval("1 + 1", "oom.js"));
    assert_eq!(r.value, Some(json!(2)));
}

#[test]
fn multi_context_isolation() {
    let rt = Runtime::new().unwrap();
    let mut a = rt.new_context().unwrap();
    let mut b = rt.new_context().unwrap();
    ok(a.eval("globalThis.marker = 'A'; 1", "a.js"));
    ok(b.eval("globalThis.marker = 'B'; 1", "b.js"));
    let ra = ok(a.eval("globalThis.marker", "a.js"));
    let rb = ok(b.eval("globalThis.marker", "b.js"));
    assert_eq!(ra.value, Some(json!("A")));
    assert_eq!(rb.value, Some(json!("B")));
}

#[test]
fn host_function_roundtrip() {
    let (_rt, mut ctx) = rt_ctx();
    ctx.register_fn("add", 2, |_ctx, args| {
        let a = args.first().map(|v| v.to_json()).unwrap_or(json!(0));
        let b = args.get(1).map(|v| v.to_json()).unwrap_or(json!(0));
        let sum = a.as_f64().unwrap_or(0.0) + b.as_f64().unwrap_or(0.0);
        Ok(json!(sum))
    })
    .unwrap();

    let r = ok(ctx.eval("add(2, 3)", "h.js"));
    assert_eq!(r.value, Some(json!(5)));

    // String/object args and return values pass through.
    ctx.register_fn("echo_obj", 1, |_ctx, args| {
        let name = args
            .first()
            .and_then(|v| v.to_json().as_str().map(str::to_owned))
            .unwrap_or_default();
        Ok(json!({ "hello": name, "n": [1, 2] }))
    })
    .unwrap();
    let r = ok(ctx.eval("echo_obj('kyvelix')", "h.js"));
    let v = r.value.unwrap();
    assert_eq!(v["hello"], json!("kyvelix"));
    assert_eq!(v["n"], json!([1, 2]));

    // Host error surfaces as a JS exception.
    ctx.register_fn("fail", 0, |_ctx, _args| Err("boom".to_string()))
        .unwrap();
    let err = ctx.eval("fail()", "h.js").result.unwrap_err();
    assert_eq!(err.name, "InternalError");
    assert!(err.message.contains("boom"), "{:?}", err.message);
}

#[test]
fn host_function_reentrancy_no_deadlock() {
    // A host-fn closure that evaluates JS calling ANOTHER host fn on the
    // same context must not deadlock on the registry mutex: the
    // trampoline clones the closure out and drops the guard before
    // invoking it. (Regression test: the lock used to be held across
    // the closure call — same-thread re-entry hung forever.)
    let (_rt, mut ctx) = rt_ctx();
    ctx.register_fn("other", 0, |_ctx, _args| Ok(json!("inner-ok")))
        .unwrap();
    ctx.register_fn_js("outer", 0, |ctx, _args| {
        ctx.eval_value_or_pending("other()", "reenter.js")
            .map_err(|()| jsrt::HostJsError::Message("nested eval failed".to_string()))
    })
    .unwrap();
    let r = ok(ctx.eval("outer()", "h.js"));
    assert_eq!(r.value, Some(json!("inner-ok")));

    // Nested register_fn_js -> register_fn_js re-entry too.
    ctx.register_fn_js("inner_js", 0, |ctx, _args| {
        ctx.eval_value_or_pending("'js-inner'", "reenter.js")
            .map_err(|()| jsrt::HostJsError::Message("nested eval failed".to_string()))
    })
    .unwrap();
    ctx.register_fn_js("outer_js", 0, |ctx, _args| {
        ctx.eval_value_or_pending("inner_js()", "reenter.js")
            .map_err(|()| jsrt::HostJsError::Message("nested eval failed".to_string()))
    })
    .unwrap();
    let r = ok(ctx.eval("outer_js()", "h.js"));
    assert_eq!(r.value, Some(json!("js-inner")));
}

#[test]
fn eval_timeout_interrupts_infinite_loop() {
    use std::time::{Duration, Instant};
    let (_rt, mut ctx) = rt_ctx();
    let t0 = Instant::now();
    let out = ctx.eval_with_timeout("while (true) {}", "loop.js", Duration::from_millis(100));
    assert!(t0.elapsed() < Duration::from_secs(5), "timeout did not fire");
    let err = out.result.unwrap_err();
    assert!(
        err.message.contains("interrupted") || err.name == "InternalError",
        "unexpected: {err:?}"
    );
    // Usable afterwards.
    let r = ok(ctx.eval("'alive'", "loop.js"));
    assert_eq!(r.value, Some(json!("alive")));
}

#[test]
fn engine_version_is_ng() {
    let v = Runtime::engine_version();
    assert!(v.starts_with("0.10"), "unexpected engine version: {v}");
}

#[test]
fn eval_result_serialization_is_cdp_shaped() {
    let (_rt, mut ctx) = rt_ctx();
    let out = ctx.eval("({x: 1})", "s.js");
    let j = serde_json::to_value(&out).unwrap();
    assert_eq!(j["result"]["Ok"]["type"], json!("object"));
    // snake name check: "type" key exists, V8-style
    assert!(j["result"]["Ok"].get("value").is_some());
}
