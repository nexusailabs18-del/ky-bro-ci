//! KYVELIX-WKA55 — sliced page-JS evaluation + plateau probe hook.
//!
//! Pins the primitive the cdp escalation loop consumes (see
//! `jsrt::slice` module docs):
//!
//! * `Continue` runs the SAME evaluation to completion (global state is the
//!   unsliced one) and the probe is polled at the slice cadence;
//! * `Plateau` aborts a long evaluation mid-way (the asos case: a huge bundle
//!   that never yields to the between-scripts probe);
//! * `Deadline` (probe) and the hard `ceiling` both cut a genuinely infinite
//!   script — no new hangs;
//! * the QuickJS microtask pump is sliceable and leaves the remainder queued
//!   on a stop (fail-open), so a self-feeding promise chain cannot hang.
//!
//! The QuickJS cases always run (default engine); the JSC cases run under
//! `--features backend-jsc`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle, RuntimeOptions};
use jsrt::slice::{self, SliceControl, SliceOutcome, SliceVerdict};

fn qjs_ctx() -> Box<dyn JsContextHandle> {
    let rt = jsrt::backends::quickjs::QuickJsEngine
        .new_runtime(RuntimeOptions::default())
        .expect("quickjs runtime");
    rt.new_context().expect("quickjs context")
}

fn register_tick(ctx: &mut dyn JsContextHandle, ctr: Arc<AtomicUsize>) {
    ctx.register_fn(
        "__ky_tick",
        0,
        Box::new(move |_c, _a| {
            let n = ctr.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(serde_json::json!(n))
        }),
    )
    .expect("register __ky_tick");
}

fn outcome_name<T>(o: &SliceOutcome<T, jsrt::JsError>) -> &'static str {
    match o {
        SliceOutcome::Completed(_) => "completed",
        SliceOutcome::PlateauStopped => "plateau",
        SliceOutcome::DeadlineStopped => "deadline",
        SliceOutcome::Exception(_) => "exception",
    }
}

/// `Continue` never stops the eval: it runs to completion and the probe is
/// polled at least once across a multi-hundred-ms evaluation.
#[test]
fn continue_runs_to_completion_and_probes_fire() {
    let mut ctx = qjs_ctx();
    let ctr = Arc::new(AtomicUsize::new(0));
    register_tick(&mut *ctx, ctr.clone());
    let probes = Arc::new(AtomicUsize::new(0));
    let p = probes.clone();
    let ctl = SliceControl::with_slice(
        Arc::new(move || {
            p.fetch_add(1, Ordering::SeqCst);
            SliceVerdict::Continue
        }),
        Duration::from_millis(2),
    );
    let code = "for (var i=0;i<200000;i++){ __ky_tick(); } 1";
    let out = slice::eval_sliced(&mut *ctx, code, "wka55.js", Some(Duration::from_secs(20)), &ctl);
    assert_eq!(outcome_name(&out), "completed", "expected completion");
    assert_eq!(ctr.load(Ordering::SeqCst), 200000, "loop must run to the end");
    assert!(
        probes.load(Ordering::SeqCst) >= 1,
        "the probe must be polled during a long eval"
    );
}

/// `Plateau` cuts a long single evaluation mid-way (the WKA51 asos defect).
#[test]
fn plateau_stops_midway() {
    let mut ctx = qjs_ctx();
    let ctr = Arc::new(AtomicUsize::new(0));
    register_tick(&mut *ctx, ctr.clone());
    let c2 = ctr.clone();
    let ctl = SliceControl::with_slice(
        Arc::new(move || {
            if c2.load(Ordering::SeqCst) >= 30_000 {
                SliceVerdict::Plateau
            } else {
                SliceVerdict::Continue
            }
        }),
        Duration::from_millis(2),
    );
    let code = "for (var i=0;i<2000000;i++){ __ky_tick(); } 1";
    let out = slice::eval_sliced(&mut *ctx, code, "wka55.js", Some(Duration::from_secs(30)), &ctl);
    assert_eq!(outcome_name(&out), "plateau", "plateau must stop the eval");
    let n = ctr.load(Ordering::SeqCst);
    assert!(n >= 30_000, "must reach the threshold, n={n}");
    assert!(n < 2_000_000, "must be cut before finishing, n={n}");
    assert_eq!(ctl.verdict(), Some(SliceVerdict::Plateau));
}

/// A probe `Deadline` verdict stops the eval immediately (no ceiling needed).
#[test]
fn probe_deadline_verdict_stops() {
    let mut ctx = qjs_ctx();
    let ctl = SliceControl::with_slice(
        Arc::new(|| SliceVerdict::Deadline),
        Duration::from_millis(2),
    );
    let out = slice::eval_sliced(
        &mut *ctx,
        "var x=0; while(true){x++;}",
        "wka55.js",
        None,
        &ctl,
    );
    assert_eq!(outcome_name(&out), "deadline");
    assert_eq!(ctl.verdict(), Some(SliceVerdict::Deadline));
}

/// A genuinely infinite script is still cut by the hard ceiling — no new hang.
#[test]
fn infinite_loop_is_cut_by_ceiling() {
    let mut ctx = qjs_ctx();
    let ctl = SliceControl::with_slice(
        Arc::new(|| SliceVerdict::Continue),
        Duration::from_millis(5),
    );
    let t = Instant::now();
    let out = slice::eval_sliced(
        &mut *ctx,
        "while(true){}",
        "wka55.js",
        Some(Duration::from_millis(300)),
        &ctl,
    );
    let el = t.elapsed();
    assert_eq!(outcome_name(&out), "deadline", "infinite loop must be cut");
    assert!(el < Duration::from_secs(3), "cut must be prompt, el={el:?}");
}

/// A completed sliced eval observes exactly the unsliced global state.
#[test]
fn completed_slice_matches_unsliced_result() {
    let mut ctx = qjs_ctx();
    let ctl = SliceControl::with_slice(
        Arc::new(|| SliceVerdict::Continue),
        Duration::from_millis(1),
    );
    let out = slice::eval_sliced(
        &mut *ctx,
        "var a=[]; for(var i=0;i<100000;i++){a.push(i);} a.length",
        "wka55.js",
        Some(Duration::from_secs(10)),
        &ctl,
    );
    match out {
        SliceOutcome::Completed(v) => assert_eq!(v.to_json().as_i64(), Some(100000)),
        other => panic!("expected completion, got {}", outcome_name(&other)),
    }
}

/// The QuickJS microtask pump is sliceable: a self-feeding promise chain is cut
/// by the probe and the drain returns Ok (remaining jobs stay queued).
#[test]
fn self_feeding_microtask_is_cut_by_probe() {
    let mut ctx = qjs_ctx();
    let _ = ctx.eval("(function f(){ Promise.resolve().then(f); })(); 0", "wka55.js");
    let probes = Arc::new(AtomicUsize::new(0));
    let p = probes.clone();
    let ctl = SliceControl::with_slice(
        Arc::new(move || {
            let n = p.fetch_add(1, Ordering::SeqCst) + 1;
            if n >= 3 {
                SliceVerdict::Plateau
            } else {
                SliceVerdict::Continue
            }
        }),
        Duration::from_millis(1),
    );
    let t = Instant::now();
    let n = slice::run_jobs_sliced(&mut *ctx, &ctl);
    assert!(n.is_ok(), "drain must fail-open, got {n:?}");
    assert!(t.elapsed() < Duration::from_secs(5), "must not hang");
    assert_eq!(ctl.verdict(), Some(SliceVerdict::Plateau));
}

#[cfg(feature = "backend-jsc")]
mod jsc {
    use super::*;
    use jsrt::backends::jsc::JscEngine;

    fn jsc_ctx() -> Box<dyn JsContextHandle> {
        let engine = JscEngine::new().expect("JscEngine::new");
        let rt = engine
            .new_runtime(RuntimeOptions::default())
            .expect("jsc runtime");
        let mut ctx = rt.new_context().expect("jsc context");
        engine.create_web_api_registry().register_all(&mut *ctx);
        ctx
    }

    /// JSC: a genuinely infinite script is cut by the ceiling via the watchdog.
    #[test]
    fn jsc_infinite_loop_is_cut() {
        let mut ctx = jsc_ctx();
        let ctl = SliceControl::with_slice(
            Arc::new(|| SliceVerdict::Continue),
            Duration::from_millis(5),
        );
        let t = Instant::now();
        let out = slice::eval_sliced(
            &mut *ctx,
            "while(true){}",
            "wka55.js",
            Some(Duration::from_millis(400)),
            &ctl,
        );
        assert_eq!(outcome_name(&out), "deadline", "JSC infinite loop must cut");
        assert!(t.elapsed() < Duration::from_secs(5), "must not hang");
    }

    /// JSC: a probe `Plateau` verdict terminates the world's script.
    #[test]
    fn jsc_plateau_stops() {
        let mut ctx = jsc_ctx();
        let ctl = SliceControl::with_slice(
            Arc::new(|| SliceVerdict::Plateau),
            Duration::from_millis(2),
        );
        let out = slice::eval_sliced(
            &mut *ctx,
            "var x=0; while(true){x++;}",
            "wka55.js",
            None,
            &ctl,
        );
        assert_eq!(outcome_name(&out), "plateau");
    }
}
