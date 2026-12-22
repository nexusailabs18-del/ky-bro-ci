//! Interrupt / deadline tests (agent D).
//!
//! QuickJS polls ONE interrupt handler per runtime (`JS_SetInterruptHandler`
//! is runtime-global). jsrt attaches a trampoline once at runtime creation;
//! the trampoline checks (1) an `AtomicI64` eval deadline (ms since epoch,
//! `0` = none) and (2) an optional custom handler. The deadline is armed
//! only for the dynamic extent of a single `eval_*_with_timeout` call via a
//! nesting- and panic-safe guard, so it can never leak into `run_jobs` or
//! into other contexts' work.

use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle};
use jsrt::backends::quickjs::QuickJsEngine;
use jsrt::Runtime;
use jsrt::engine::RuntimeOptions as EngineRuntimeOptions;
use std::time::{Duration, Instant};

fn rt_ctx() -> (Runtime, jsrt::Context) {
    let rt = Runtime::new().unwrap();
    let ctx = rt.new_context().unwrap();
    (rt, ctx)
}

fn ok(out: jsrt::EvalOutcome) -> jsrt::RemoteObject {
    out.result.expect("eval should succeed")
}

fn is_interrupt(out: &jsrt::EvalOutcome) -> bool {
    match &out.result {
        Err(e) => e.message.contains("interrupted") || e.name == "InternalError",
        Ok(_) => false,
    }
}

// -------------------------------------------------------------------
// (a) `while(true){}` with a 300ms deadline returns with an interrupt
//     outcome (not a hang) — low-level and engine-agnostic paths.
// -------------------------------------------------------------------

#[test]
fn infinite_loop_low_level_deadline_interrupts() {
    let (_rt, mut ctx) = rt_ctx();
    let t0 = Instant::now();
    let out = ctx.eval_with_timeout("while (true) {}", "loop.js", Duration::from_millis(300));
    let elapsed = t0.elapsed();
    eprintln!("low-level while(true){{}} + 300ms deadline: elapsed={elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(1),
        "deadline did not fire in time: {elapsed:?}"
    );
    assert!(is_interrupt(&out), "expected interrupt outcome, got {out:?}");
    // The context is still usable after the interrupt.
    let r = ok(ctx.eval("'alive'", "loop.js"));
    assert_eq!(r.value, Some(serde_json::json!("alive")));
}

#[test]
fn infinite_loop_engine_agnostic_deadline_interrupts() {
    // Regression: the engine-agnostic `eval_with_timeout` used to be a
    // no-op that ignored `timeout` and hung forever on runaway scripts.
    let engine = QuickJsEngine;
    let rt = engine
        .new_runtime(EngineRuntimeOptions::default())
        .expect("runtime");
    let mut ctx = rt.new_context().expect("context");

    let t0 = Instant::now();
    let out = ctx.eval_with_timeout("while (true) {}", "loop.js", Duration::from_millis(300));
    let elapsed = t0.elapsed();
    eprintln!("engine-agnostic while(true){{}} + 300ms deadline: elapsed={elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(1),
        "engine-agnostic deadline did not fire in time: {elapsed:?}"
    );
    let err = out.err().expect("expected interrupt error");
    let msg = err.to_string();
    assert!(
        msg.contains("interrupted") || msg.contains("InternalError"),
        "unexpected error: {msg}"
    );

    // Still usable afterwards.
    let v = ctx.eval("'alive'", "loop.js").expect("eval after interrupt");
    assert_eq!(v.to_display_string(), "alive");
}

// -------------------------------------------------------------------
// (b) Normal evals are unaffected (no deadline armed).
// -------------------------------------------------------------------

#[test]
fn normal_evals_unaffected() {
    let (_rt, mut ctx) = rt_ctx();
    let r = ok(ctx.eval("6 * 7", "t.js"));
    assert_eq!(r.value, Some(serde_json::json!(42)));
    let r = ok(ctx.eval("'hello' + ' ' + 'world'", "t.js"));
    assert_eq!(r.value, Some(serde_json::json!("hello world")));
    // Promise + jobs still work with no deadline involved.
    let r = ok(ctx.eval("Promise.resolve(21).then(v => v * 2)", "t.js"));
    assert_eq!(r.subtype.as_deref(), Some("promise"));
    let n = ctx.run_jobs().unwrap();
    assert_eq!(n, 1);
    let r = ok(ctx.eval("globalThis.__x = 5; __x + 1", "t.js"));
    assert_eq!(r.value, Some(serde_json::json!(6)));
}

#[test]
fn deadline_does_not_leak_into_later_evals() {
    // An interrupted eval must not poison the runtime: a subsequent
    // no-deadline eval of the same shape completes fine.
    let (_rt, mut ctx) = rt_ctx();
    let out = ctx.eval_with_timeout("while (true) {}", "loop.js", Duration::from_millis(200));
    assert!(is_interrupt(&out));

    let t0 = Instant::now();
    let out = ctx.eval("let s = 0; for (let i = 0; i < 1000000; i++) s += i; s", "big.js");
    let elapsed = t0.elapsed();
    eprintln!("post-interrupt 1M-iteration eval (no deadline): elapsed={elapsed:?}");
    assert!(out.result.is_ok(), "no-deadline eval was killed: {out:?}");
    assert_eq!(
        ok(out).value,
        Some(serde_json::json!(499_999_500_000.0))
    );
}

#[test]
fn raw_runtime_deadline_api_works() {
    let rt = Runtime::new().unwrap();
    let mut ctx = rt.new_context().unwrap();

    rt.install_deadline(Duration::from_millis(250));
    let out = ctx.eval("while (true) {}", "loop.js");
    assert!(is_interrupt(&out), "raw install_deadline did not fire");

    rt.clear_deadline();
    let r = ok(ctx.eval("1 + 1", "loop.js"));
    assert_eq!(r.value, Some(serde_json::json!(2)));
}

// -------------------------------------------------------------------
// (c) Two contexts on one runtime: a deadline set by context A's eval
//     must not kill context B's work (jobs run after A's eval).
// -------------------------------------------------------------------

#[test]
fn deadline_is_scoped_to_one_context_eval() {
    let rt = Runtime::new().unwrap();
    let mut ctx_a = rt.new_context().unwrap();
    let mut ctx_b = rt.new_context().unwrap();

    // B schedules a promise job (runs later, via the runtime job queue).
    let out = ctx_b
        .eval_value(
            "globalThis.bRan = false; Promise.resolve().then(() => { globalThis.bRan = true; }); 'scheduled'",
            "b-schedule.js",
        )
        .expect("b schedule");
    assert_eq!(out.to_display_string(), "scheduled");

    // A runs a bounded eval under a deadline.
    let t0 = Instant::now();
    let out = ctx_a.eval_with_timeout(
        "let s = 0; for (let i = 0; i < 200000; i++) s += i; s",
        "a.js",
        Duration::from_secs(5),
    );
    eprintln!("context A bounded eval under 5s deadline: elapsed={:?}", t0.elapsed());
    assert!(out.result.is_ok(), "A's bounded eval failed: {out:?}");

    // B's pending job still runs afterwards: A's deadline is gone.
    let n = ctx_b.run_jobs().expect("b run_jobs");
    assert_eq!(n, 1, "B's job did not run after A's deadline eval");
    let flag = ctx_b.eval_value("bRan", "b-check.js").expect("b check");
    assert_eq!(flag.to_display_string(), "true");

    // And B can eval normally.
    let r = ok(ctx_b.eval("2 + 2", "b.js"));
    assert_eq!(r.value, Some(serde_json::json!(4)));
}

#[test]
fn interrupted_context_a_does_not_poison_context_b() {
    let rt = Runtime::new().unwrap();
    let mut ctx_a = rt.new_context().unwrap();
    let mut ctx_b = rt.new_context().unwrap();

    // A's runaway eval is interrupted...
    let out = ctx_a.eval_with_timeout("while (true) {}", "a.js", Duration::from_millis(250));
    assert!(is_interrupt(&out));

    // ...B schedules + runs a job and evals fine afterwards.
    ctx_b
        .eval_value(
            "globalThis.bOk = false; Promise.resolve().then(() => { globalThis.bOk = true; }); 'scheduled'",
            "b-schedule.js",
        )
        .expect("b schedule");
    let n = ctx_b.run_jobs().expect("b run_jobs");
    assert_eq!(n, 1);
    let flag = ctx_b.eval_value("bOk", "b-check.js").expect("b check");
    assert_eq!(flag.to_display_string(), "true");
    let r = ok(ctx_b.eval("3 * 3", "b.js"));
    assert_eq!(r.value, Some(serde_json::json!(9)));
}

// -------------------------------------------------------------------
// (d) A long-but-legit computation (1M-iteration loop) with a 5s
//     deadline completes fine.
// -------------------------------------------------------------------

#[test]
fn long_legit_computation_completes_under_deadline() {
    let (_rt, mut ctx) = rt_ctx();
    let t0 = Instant::now();
    let out = ctx.eval_with_timeout(
        "let s = 0; for (let i = 0; i < 1000000; i++) { s += i; } s",
        "big.js",
        Duration::from_secs(5),
    );
    let elapsed = t0.elapsed();
    eprintln!("1M-iteration loop under 5s deadline: elapsed={elapsed:?}");
    assert!(out.result.is_ok(), "legit computation was killed: {out:?}");
    assert_eq!(ok(out).value, Some(serde_json::json!(499_999_500_000.0)));
}

// -------------------------------------------------------------------
// Engine-agnostic custom interrupt handler (was a no-op).
// -------------------------------------------------------------------

#[test]
fn engine_agnostic_custom_interrupt_handler_fires() {
    let engine = QuickJsEngine;
    let rt = engine
        .new_runtime(EngineRuntimeOptions::default())
        .expect("runtime");
    // Always-interrupt handler: the first interpreter poll kills the loop.
    rt.set_interrupt_handler(Box::new(|| true));
    let mut ctx = rt.new_context().expect("context");

    let t0 = Instant::now();
    let out = ctx.eval("while (true) {}", "loop.js");
    let elapsed = t0.elapsed();
    eprintln!("custom always-true handler on while(true){{}}: elapsed={elapsed:?}");
    assert!(elapsed < Duration::from_secs(1), "handler did not fire");
    let err = out.err().expect("expected interrupt error");
    assert!(
        err.to_string().contains("interrupted") || err.to_string().contains("InternalError"),
        "unexpected error: {err}"
    );
}

#[test]
fn nested_eval_in_host_fn_bounded_by_outer_deadline() {
    // A host fn runs a reentrant eval. Host-fn closures receive a borrowed
    // Context facade (no runtime handle), so the inner eval cannot arm its
    // own deadline — but it is still bounded by the runtime-global OUTER
    // deadline: the interrupt fires inside the inner while(true){}, the
    // host fn observes it, and the outer eval still completes. No deadline
    // leaks past the outer eval window.
    let (_rt, mut ctx) = rt_ctx();
    ctx.register_fn("nested_eval", 0, |ctx, _args| {
        let inner = ctx.eval_with_timeout("while (true) {}", "inner.js", Duration::from_millis(300));
        Ok(serde_json::json!({ "interrupted": inner.result.is_err() }))
    })
    .expect("register nested fn");

    let t0 = Instant::now();
    let out = ctx.eval_with_timeout(
        "var r = nested_eval(); r.interrupted ? 'outer-survived' : 'inner-not-interrupted'",
        "outer.js",
        Duration::from_millis(400),
    );
    let elapsed = t0.elapsed();
    eprintln!("nested eval bounded by outer 400ms deadline: elapsed={elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(1),
        "outer deadline did not bound the nested eval: {elapsed:?}"
    );
    let r = ok(out);
    assert_eq!(r.value, Some(serde_json::json!("outer-survived")));

    // And the runtime is clean afterwards (no leaked deadline).
    let r = ok(ctx.eval("1 + 1", "after.js"));
    assert_eq!(r.value, Some(serde_json::json!(2)));
}

#[test]
fn custom_handler_replaced_by_no_op_handler() {
    let engine = QuickJsEngine;
    let rt = engine
        .new_runtime(EngineRuntimeOptions::default())
        .expect("runtime");
    let mut ctx = rt.new_context().expect("context");

    // Arm, then disarm via a never-true handler.
    rt.set_interrupt_handler(Box::new(|| true));
    rt.set_interrupt_handler(Box::new(|| false));

    let out = ctx.eval("let s = 0; for (let i = 0; i < 100000; i++) s += i; s", "ok.js");
    assert!(out.is_ok(), "disarmed handler still interrupted");
}
