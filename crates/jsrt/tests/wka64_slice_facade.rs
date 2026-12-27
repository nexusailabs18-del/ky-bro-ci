//! KYVELIX-WKA64 — the sliced-eval probe must fire on the **cdp shape**.
//!
//! WKA55 landed `jsrt::slice` and proved it in this harness, but when cdp wired
//! it into the escalation path the probe never fired (`plateau_probes == 0` on a
//! synthetic single-bundle fixture and on live asos). The reason is the shape,
//! not the primitive: cdp does **not** evaluate page bundles on the owned
//! `&Context` the host holds. The page's scripts run through
//! `__kyvelix_eval_script`, a **host fn** that re-enters the engine with a
//! borrowed `QuickJsContext` facade (`Context { inner: None }` — see
//! `function::host_trampoline_engine_inner`), and on that facade
//! `Context::eval_sliced` used to take the "no interrupt support" branch and run
//! a plain, unsliced eval. The probe was never installed on the runtime the
//! engine actually polls.
//!
//! These tests pin the cdp shape without cdp: a host fn that calls
//! `slice::eval_sliced` on the `&mut dyn JsContextHandle` it is handed, inside
//! an outer eval that is *not* sliced (the load-document lane).
//!
//! 1. the probe fires inside a long facade eval (it used to be 0);
//! 2. `Plateau` cuts a long facade eval mid-way (the WKA51 asos defect);
//! 3. a genuinely infinite facade script is still cut by the ceiling;
//! 4. a sliced eval nested inside a sliced outer eval does NOT restart the
//!    cadence (a lane of short scripts must still be sampled);
//! 5. the caller's interrupt handler is restored and the nesting counter is
//!    not left latched after a cut (later evals are unaffected).
//!
//! QuickJS only (the facade hole is QuickJS-only: a JSC host fn carries the
//! `Arc<JscShared>` and its `eval_sliced` already reaches the group poll
//! handler), so this file runs on the default build and under
//! `--features backend-jsc` unchanged.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle, JsValueHandle, RuntimeOptions};
use jsrt::slice::{self, SliceControl, SliceOutcome, SliceVerdict};

fn qjs_ctx() -> Box<dyn JsContextHandle> {
    let rt = jsrt::backends::quickjs::QuickJsEngine
        .new_runtime(RuntimeOptions::default())
        .expect("quickjs runtime");
    rt.new_context().expect("quickjs context")
}

fn tag<T, E>(o: &SliceOutcome<T, E>) -> &'static str {
    match o {
        SliceOutcome::Completed(_) => "completed",
        SliceOutcome::PlateauStopped => "plateau",
        SliceOutcome::DeadlineStopped => "deadline",
        SliceOutcome::Exception(_) => "exception",
    }
}

/// Install `__ky_facade_eval(code)` — a host fn that runs a page bundle through
/// `slice::eval_sliced` on the facade handle it is given, exactly like cdp's
/// `__kyvelix_eval_script`. Returns the slice verdict tag as a JS string.
fn register_facade_eval(
    ctx: &mut dyn JsContextHandle,
    control: SliceControl,
    ceiling: Option<Duration>,
) {
    ctx.register_fn(
        "__ky_facade_eval",
        1,
        Box::new(
            move |c: &mut dyn JsContextHandle, args: &[Box<dyn JsValueHandle>]| {
                let code = args
                    .first()
                    .map(|a| a.to_display_string())
                    .unwrap_or_default();
                let out = slice::eval_sliced(c, &code, "facade-bundle.js", ceiling, &control);
                Ok(serde_json::Value::String(tag(&out).to_string()))
            },
        ),
    )
    .expect("register __ky_facade_eval");
}

/// A wall-clock-bound JS loop: `ms` of page JS, deterministic on any host.
fn busy(ms: u64) -> String {
    format!("var __t=Date.now(); while(Date.now()-__t<{ms}){{}} 'ok'")
}

/// Minimal JSON string literal for a JS source (the tests only pass ASCII).
fn js_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// (1) The probe fires inside a long eval invoked through the facade, even
/// though the OUTER eval is a plain (unsliced) eval — the cdp load-document
/// shape. Before WKA64 this saw 0 probes.
#[test]
fn facade_sliced_eval_fires_probe() {
    let mut ctx = qjs_ctx();
    let probes = Arc::new(AtomicUsize::new(0));
    let p = probes.clone();
    let ctl = SliceControl::with_slice(
        Arc::new(move || {
            p.fetch_add(1, Ordering::SeqCst);
            SliceVerdict::Continue
        }),
        Duration::from_millis(10),
    );
    register_facade_eval(&mut *ctx, ctl, Some(Duration::from_secs(20)));

    let out = ctx
        .eval(
            &format!("__ky_facade_eval({})", js_str(&busy(300))),
            "wka64-outer.js",
        )
        .expect("outer eval");
    assert_eq!(out.to_display_string(), "completed", "eval must complete");
    assert!(
        probes.load(Ordering::SeqCst) >= 1,
        "the probe must be polled inside a facade eval (WKA53: it was 0)"
    );
}

/// (2) `Plateau` cuts a long facade eval mid-way — the asos shape: one huge
/// bundle that never yields to the between-scripts probe.
#[test]
fn facade_sliced_plateau_stops_midway() {
    let mut ctx = qjs_ctx();
    let probes = Arc::new(AtomicUsize::new(0));
    let p = probes.clone();
    let ctl = SliceControl::with_slice(
        Arc::new(move || {
            if p.fetch_add(1, Ordering::SeqCst) + 1 >= 2 {
                SliceVerdict::Plateau
            } else {
                SliceVerdict::Continue
            }
        }),
        Duration::from_millis(10),
    );
    let verdict_seen = ctl.clone();
    register_facade_eval(&mut *ctx, ctl, Some(Duration::from_secs(30)));

    let t = Instant::now();
    let out = ctx
        .eval(
            &format!("__ky_facade_eval({})", js_str(&busy(5000))),
            "wka64-outer.js",
        )
        .expect("outer eval");
    let el = t.elapsed();
    assert_eq!(
        out.to_display_string(),
        "plateau",
        "plateau must stop the eval"
    );
    assert!(
        el < Duration::from_secs(3),
        "the 5 s bundle must be cut at the probe, el={el:?}"
    );
    assert_eq!(
        verdict_seen.take_verdict(),
        Some(SliceVerdict::Plateau),
        "the host must be able to read the stop verdict afterwards"
    );
}

/// (3) A genuinely infinite facade script is still cut by the hard ceiling.
#[test]
fn facade_infinite_loop_still_cut_by_ceiling() {
    let mut ctx = qjs_ctx();
    let ctl = SliceControl::with_slice(
        Arc::new(|| SliceVerdict::Continue),
        Duration::from_millis(5),
    );
    register_facade_eval(&mut *ctx, ctl, Some(Duration::from_millis(300)));

    let t = Instant::now();
    let out = ctx
        .eval("__ky_facade_eval('while(true){}')", "wka64-outer.js")
        .expect("outer eval");
    let el = t.elapsed();
    assert_eq!(
        out.to_display_string(),
        "deadline",
        "infinite loop must be cut"
    );
    assert!(el < Duration::from_secs(3), "cut must be prompt, el={el:?}");
}

/// (4) A sliced eval nested inside a sliced outer eval must NOT restart the
/// probe cadence: three ~200 ms facade scripts under one 150 ms cadence are
/// sampled, whereas a per-nested `reset()` would restart the clock at every
/// script boundary and never fire (a lane of many short scripts).
#[test]
fn nested_slice_keeps_outer_cadence() {
    let mut ctx = qjs_ctx();
    let probes = Arc::new(AtomicUsize::new(0));
    let p = probes.clone();
    let ctl = SliceControl::with_slice(
        Arc::new(move || {
            p.fetch_add(1, Ordering::SeqCst);
            SliceVerdict::Continue
        }),
        Duration::from_millis(150),
    );
    register_facade_eval(&mut *ctx, ctl.clone(), Some(Duration::from_secs(30)));

    // The OUTER eval is sliced too (cdp would slice the lane); each script
    // re-enters through the host fn and is sliced again (nested).
    let one = format!("__ky_facade_eval({})", js_str(&busy(200)));
    let code = format!("[{one},{one},{one}].join(',')");
    let out = slice::eval_sliced(
        &mut *ctx,
        &code,
        "wka64-lane.js",
        Some(Duration::from_secs(30)),
        &ctl,
    );
    assert_eq!(tag(&out), "completed", "all three scripts must complete");
    assert!(
        probes.load(Ordering::SeqCst) >= 1,
        "the outer cadence must keep sampling across nested scripts"
    );
}

/// (5) Hygiene: after a ceiling cut the caller's handler is restored and the
/// nesting counter is not left latched — a later plain eval is untouched and a
/// later sliced eval probes again.
#[test]
fn handler_restored_after_sliced_facade_eval() {
    let mut ctx = qjs_ctx();
    let probes = Arc::new(AtomicUsize::new(0));
    let p = probes.clone();
    let ctl = SliceControl::with_slice(
        Arc::new(move || {
            p.fetch_add(1, Ordering::SeqCst);
            SliceVerdict::Continue
        }),
        Duration::from_millis(10),
    );
    register_facade_eval(&mut *ctx, ctl.clone(), Some(Duration::from_millis(300)));

    // 1. cut an infinite facade script.
    let cut = ctx
        .eval("__ky_facade_eval('while(true){}')", "wka64-outer.js")
        .expect("outer eval");
    assert_eq!(cut.to_display_string(), "deadline");

    // 2. a plain eval afterwards is not interrupted and sees the global state.
    let plain = ctx.eval("1+1", "wka64-plain.js").expect("plain eval");
    assert_eq!(
        plain.to_json().as_i64(),
        Some(2),
        "plain eval must be untouched"
    );

    // 3. a fresh sliced facade eval probes again (depth counter not stuck).
    let before = probes.load(Ordering::SeqCst);
    let again = ctx
        .eval(
            &format!("__ky_facade_eval({})", js_str(&busy(120))),
            "wka64-outer.js",
        )
        .expect("outer eval");
    assert_eq!(again.to_display_string(), "completed");
    assert!(
        probes.load(Ordering::SeqCst) > before,
        "slicing must work again after a cut (nesting counter not latched)"
    );
}
