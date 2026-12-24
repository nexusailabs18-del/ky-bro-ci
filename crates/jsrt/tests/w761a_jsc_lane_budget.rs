//! KYVELIX-W761A — the JSC lane watchdogs (script budget + job-pump budget).
//!
//! Until W761A the JSC backend had **no** execution bound on either lane:
//!
//! * `crate::jobs::script_budget()` was armed only by the QuickJS eval funnel
//!   (`Context::eval_value_ref` → `RuntimeInner`), so `JsContextHandle::eval`
//!   on JSC ran until the page's script finished on its own;
//! * `crate::jobs::job_pump_budget()` was armed only by QuickJS's
//!   `run_jobs_inner`, and W733A left the JSC checkpoint unbounded on purpose
//!   after arming the group limit around an EMPTY boundary eval made the
//!   checkpoint drain nothing (WPT `nameditem-02` → "zero sub-tests", 3/3).
//!
//! Measured cost of the gap (W761A, CI artifact `15ec2d19`, extraction mode,
//! one fixture whose `DOMContentLoaded` handler starts a self-feeding promise
//! chain): QuickJS cut the checkpoint at **15 009 ms** (its 15 s job budget)
//! and the document reached `complete`; JSC burned **99 % CPU for the whole
//! 45 s cap with 0/6 `Runtime.evaluate` polls answered**, `readyState` never
//! leaving the commit's DCL phase. `perf` stack of the hot thread:
//! `JSC::VM::drainMicrotasks()` ← `JSC::runInternalMicrotask` ←
//! `JSC::JSLockHolder::~JSLockHolder()` ← `JSEvaluateScript`.
//!
//! These tests pin the fix, and — the reason W733A reverted its experiment —
//! they pin that an armed budget does NOT stop a normal checkpoint from
//! draining (test 2 is the `nameditem-02` shape in miniature).
//!
//! The budgets are read through `OnceLock`s, so every test in this binary
//! shares one value; the values are constant here by construction.

#![cfg(feature = "backend-jsc")]

use jsrt::backends::jsc::JscEngine;
use jsrt::engine::{JsContextHandle, JsEngine, JsError, JsValueHandle, RuntimeOptions};
use std::time::{Duration, Instant};

/// Job-pump budget for this test binary (ms). Small enough that a cut is
/// observable, large enough that the 2 000-job legitimate chain in test 2
/// never comes close.
const JOB_BUDGET_MS: &str = "1000";
/// Script budget for this test binary (ms).
const SCRIPT_BUDGET_MS: &str = "1500";

fn mk() -> Box<dyn JsContextHandle> {
    // Must happen before the first engine call: the budget accessors cache.
    std::env::set_var("KYVELIX_JOB_PUMP_BUDGET_MS", JOB_BUDGET_MS);
    std::env::set_var("KYVELIX_SCRIPT_BUDGET_MS", SCRIPT_BUDGET_MS);
    let engine = JscEngine::new().expect("JscEngine::new");
    let rt = engine
        .new_runtime(RuntimeOptions::default())
        .expect("new_runtime");
    let mut ctx = rt.new_context().expect("new_context");
    engine.create_web_api_registry().register_all(&mut *ctx);
    ctx
}

/// `Result<Box<dyn JsValueHandle>, JsError>` is not `Debug` (the Ok side is a
/// trait object), so failure messages render it through this.
fn describe(out: &Result<Box<dyn JsValueHandle>, JsError>) -> String {
    match out {
        Ok(_) => "Ok(<value>)".to_string(),
        Err(e) => format!("Err({e})"),
    }
}

fn int(ctx: &mut dyn JsContextHandle, expr: &str) -> i64 {
    ctx.eval(expr, "probe.js")
        .expect("probe eval")
        .to_json()
        .as_i64()
        .unwrap_or(-1)
}

/// Post-cut probe: a terminated checkpoint may leave the storm's own jobs
/// queued (fail-open), so the *first* eval after a cut can itself be cut by
/// the script budget. What must hold is that the world ANSWERS within a
/// bounded number of drains — never that it is wedged.
fn int_eventually(ctx: &mut dyn JsContextHandle, expr: &str, tries: usize) -> i64 {
    for _ in 0..tries {
        if let Ok(v) = ctx.eval(expr, "probe.js") {
            if let Some(n) = v.to_json().as_i64() {
                return n;
            }
        }
        let _ = ctx.run_jobs();
    }
    -1
}

/// 1. A self-feeding promise chain is cut by the JOB-PUMP budget.
///
/// This is the YouTube/W716A shape: the chain is queued by a page script and
/// lives entirely in the microtask queue, so only the checkpoint can stop it.
#[test]
fn infinite_microtask_chain_is_cut_by_the_job_pump_budget() {
    let mut ctx = mk();
    ctx.eval(
        "globalThis.__n = 0; (function f(){ __n++; Promise.resolve().then(f); })();",
        "chain.js",
    )
    .expect("start chain");

    let t0 = Instant::now();
    let drained = ctx.run_jobs();
    let elapsed = t0.elapsed();
    eprintln!("JSC self-feeding microtask chain, 1000 ms budget: run_jobs returned in {elapsed:?} ({drained:?})");
    assert!(
        elapsed < Duration::from_secs(6),
        "checkpoint was not bounded: {elapsed:?}"
    );
    // Fail-open (the W716A contract): the cut drain is not an error to the
    // caller; the remaining jobs stay queued.
    assert!(drained.is_ok(), "a cut drain must be fail-open: {drained:?}");
    // The world is still usable and no budget leaked into later work.
    assert_eq!(int_eventually(&mut *ctx, "1 + 1", 3), 2);
}

/// 2. A NORMAL checkpoint still drains completely while a budget is armed.
///
/// This is W733A's `nameditem-02` shape in miniature: if arming the budget
/// suppressed the drain, `__done` would stay 0 and this test fails. It is the
/// guard rail for the whole change.
#[test]
fn normal_promise_chain_drains_fully_with_the_budget_armed() {
    let mut ctx = mk();
    ctx.eval(
        "globalThis.__done = 0; (function(){ var p = Promise.resolve(); \
         for (var i = 0; i < 2000; i++) { p = p.then(function(){ __done++; }); } return p; })();",
        "chain-ok.js",
    )
    .expect("start normal chain");
    ctx.run_jobs().expect("drain normal chain");
    assert_eq!(
        int(&mut *ctx, "__done"),
        2000,
        "an armed budget stopped the microtask checkpoint from draining (W733A shape)"
    );
}

/// 3. A runaway SCRIPT (not a microtask storm) is cut by the script budget on
///    the plain `eval` lane — parity with the QuickJS funnel.
#[test]
fn plain_eval_is_bounded_by_the_script_budget() {
    let mut ctx = mk();
    let t0 = Instant::now();
    let out = ctx.eval("while (true) {}", "spin.js");
    let elapsed = t0.elapsed();
    eprintln!(
        "JSC while(true){{}} on the plain eval lane, 1500 ms budget: {elapsed:?} ({})",
        describe(&out)
    );
    assert!(
        elapsed < Duration::from_secs(6),
        "plain eval was not bounded: {elapsed:?}"
    );
    assert!(
        matches!(&out, Err(JsError::Timeout) | Err(JsError::Interrupted)),
        "expected a watchdog cut, got {}", describe(&out)
    );
    // Still usable afterwards (no poisoned deadline / termination flag).
    assert_eq!(int(&mut *ctx, "'alive'.length"), 5);
}

/// 4. An explicit, EARLIER deadline is never loosened by the eval budget.
#[test]
fn explicit_deadline_is_never_loosened_by_the_eval_budget() {
    let mut ctx = mk();
    let t0 = Instant::now();
    let out = ctx.eval_with_timeout("while (true) {}", "spin2.js", Duration::from_millis(300));
    let elapsed = t0.elapsed();
    eprintln!("JSC explicit 300 ms deadline under a 1500 ms eval budget: {elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(1),
        "the eval budget loosened the caller's 300 ms deadline: {elapsed:?}"
    );
    assert!(
        matches!(&out, Err(JsError::Timeout) | Err(JsError::Interrupted)),
        "expected the explicit deadline to win, got {}", describe(&out)
    );
}

/// 5. A storm cut leaves the world ANSWERING: the next checkpoint is bounded
///    too (it must not become a second unbounded drain), and plain evals keep
///    working. (The cut is fail-open, so the storm's own remaining jobs may
///    still be queued — that is the documented W716A contract; what must not
///    happen is a hang.)
#[test]
fn a_cut_checkpoint_does_not_poison_later_drains() {
    let mut ctx = mk();
    ctx.eval(
        "globalThis.__n = 0; (function f(){ __n++; Promise.resolve().then(f); })();",
        "chain.js",
    )
    .expect("start chain");
    let _ = ctx.run_jobs();
    let after_first = int_eventually(&mut *ctx, "__n", 3);

    // The world answers after a cut.
    assert_eq!(
        int_eventually(&mut *ctx, "2 + 3", 3),
        5,
        "world unusable after a checkpoint cut"
    );

    // A second checkpoint is bounded as well (no re-wedge, no leaked budget).
    let t0 = Instant::now();
    let second = ctx.run_jobs();
    let elapsed = t0.elapsed();
    eprintln!(
        "JSC post-cut checkpoint: {elapsed:?} ({second:?}); storm counter {after_first} → {}",
        int_eventually(&mut *ctx, "__n", 2)
    );
    assert!(
        elapsed < Duration::from_secs(6),
        "the checkpoint after a cut was unbounded: {elapsed:?}"
    );
    assert!(second.is_ok(), "post-cut drain must stay fail-open: {second:?}");
}
