//! Pending-job (microtask / promise reaction) pump.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use crate::context::{Context, ExceptionInfo};
use crate::protocol::RemoteObject;

/// KYVELIX-W716A: wall-clock budget for ONE microtask drain (`run_jobs`).
///
/// The drain is `loop { JS_ExecutePendingJob }` with no natural bound: a page
/// whose promise chain keeps re-queuing work (hydration loops, `await`
/// ping-pong, fetch-bridge chains, per-frame bootstraps) spins there until the
/// queue happens to empty. Measured on the pinned engine (W716A, extraction
/// mode, QuickJS): **aliexpress.com spent 94.3 s of a 114.6 s navigation inside
/// `run_jobs`** (462 drains / 2047 jobs, `[W470A-QJS] jobs calls=462
/// ms=94286.8`), and the CDP lane starved for the whole window because the
/// drain holds the target mutex. QuickJS's interrupt hook was only armed for
/// `eval_*_with_timeout`, so the drain could not be stopped at all — W713A saw
/// it as "Runtime.evaluate never answered for 60-90 s".
///
/// The budget is armed through the same runtime interrupt hook the eval
/// deadline uses (`RuntimeInner::arm_deadline_at_most`), so:
///   * a single long job is interrupted mid-execution exactly like a runaway
///     script (the interrupt is polled from the interpreter loop);
///   * an already armed (stricter) outer deadline is never extended;
///   * the deadline is disarmed when the drain returns, so later evals and
///     later drains get a fresh budget.
///
/// When it fires the drain returns `InternalError: interrupted` and the
/// REMAINING jobs stay queued — the next drain continues where this one
/// stopped, so a page that legitimately needs 200 ms-capped slices still makes
/// progress instead of being killed.
///
/// `KYVELIX_JOB_PUMP_BUDGET_MS` overrides the budget; `0` restores the
/// pre-W716A unbounded behaviour.
///
/// **KYVELIX-W761A — the JSC backend arms the same two budgets.** Both
/// watchdogs used to live only on the QuickJS `RuntimeInner`, so
/// `JsContextHandle::eval` and the microtask checkpoint were UNBOUNDED on
/// JavaScriptCore: a page whose `DOMContentLoaded` handler starts a
/// self-feeding promise chain ran at 99 % CPU until the whole navigation was
/// abandoned (W761A: 45 s cap, 0/6 `Runtime.evaluate` polls answered,
/// `readyState` frozen at the commit's DCL phase; `perf`:
/// `JSC::VM::drainMicrotasks()` ← `JSC::runInternalMicrotask` ←
/// `JSC::JSLockHolder::~JSLockHolder()` ← `JSEvaluateScript`). The identical
/// fixture on QuickJS was cut at 15 009 ms by this budget and reached
/// `complete`.
///
/// JSC arms them through its per-context deadline
/// (`JscContext::arm_eval_budget`), with two differences from W733A's
/// reverted experiment (which made the checkpoint drain NOTHING and regressed
/// WPT `nameditem-02` 3/3): the checkpoint's boundary program is a non-empty
/// statement, and the budget is armed "at most" so an outer, earlier deadline
/// is never loosened. `crates/jsrt/tests/w761a_jsc_lane_budget.rs` pins both
/// halves — a storm is cut, and a normal 2 000-job chain still drains fully
/// with the budget armed.
const DEFAULT_JOB_PUMP_BUDGET_MS: u64 = 15_000;

/// KYVELIX-W716A: wall-clock watchdog for ONE script evaluation.
///
/// A page script (classic, deferred, module or dynamically inserted) has no
/// execution bound today: `Context::eval` arms nothing, so a runaway script —
/// or an engine-side storm re-entered from a script, e.g. the W716A grafana
/// frame-realm chain (155 `create_frame_context` calls / 140.5 s inside one
/// document load) — holds the JS lane until it finishes on its own.
///
/// 30 s is deliberately generous: it is far above any legitimate single
/// script on the pinned engine (largest observed single eval: 9.5 s frame
/// script, 4 MB prelude install ≈ 0.35 s) and far below the 60-90 s CDP
/// starvation W713A reported. `KYVELIX_SCRIPT_BUDGET_MS` overrides it; `0`
/// disables the watchdog.
///
/// KYVELIX-W761A: the JSC backend's `eval` lane arms this budget too (it used
/// to be QuickJS-only, so JSC page scripts and the pump/settle evals were
/// unbounded); see [`DEFAULT_JOB_PUMP_BUDGET_MS`] for the measurements.
const DEFAULT_SCRIPT_BUDGET_MS: u64 = 30_000;

fn budget_from_env(var: &str, default_ms: u64) -> Option<Duration> {
    let ms = match std::env::var(var) {
        Ok(v) => v.trim().parse::<u64>().unwrap_or(default_ms),
        Err(_) => default_ms,
    };
    if ms == 0 {
        None
    } else {
        Some(Duration::from_millis(ms))
    }
}

/// Budget for one microtask drain (`None` = unbounded).
pub(crate) fn job_pump_budget() -> Option<Duration> {
    static BUDGET: OnceLock<Option<Duration>> = OnceLock::new();
    *BUDGET
        .get_or_init(|| budget_from_env("KYVELIX_JOB_PUMP_BUDGET_MS", DEFAULT_JOB_PUMP_BUDGET_MS))
}

/// Watchdog for one script eval (`None` = unbounded).
pub(crate) fn script_budget() -> Option<Duration> {
    static BUDGET: OnceLock<Option<Duration>> = OnceLock::new();
    *BUDGET.get_or_init(|| budget_from_env("KYVELIX_SCRIPT_BUDGET_MS", DEFAULT_SCRIPT_BUDGET_MS))
}

/// One-shot stderr note the first time each watchdog fires (a page that hits
/// it once usually hits it repeatedly; the log must not grow per drain).
fn note_first_hit(which: &'static str, flag: &'static AtomicBool, detail: &str) {
    if !flag.swap(true, Ordering::Relaxed) {
        eprintln!(
            "[W716A] {which} budget exceeded — engine call interrupted ({detail}); \
             override with KYVELIX_JOB_PUMP_BUDGET_MS / KYVELIX_SCRIPT_BUDGET_MS (0 = off)"
        );
    }
}

static JOB_PUMP_HIT: AtomicBool = AtomicBool::new(false);
static SCRIPT_BUDGET_HIT: AtomicBool = AtomicBool::new(false);

/// KYVELIX-W716A: the eval funnel reports the first script-watchdog cut.
pub(crate) fn note_script_budget_hit(filename: &str, bytes: usize) {
    note_first_hit(
        "script-eval",
        &SCRIPT_BUDGET_HIT,
        &format!("{filename} ({bytes} B)"),
    );
}

/// KYVELIX-W761A: the JSC checkpoint (`JSC::VM::drainMicrotasks`, forced by
/// the `jsc-run-jobs.js` boundary eval) reports its first budget cut.
///
/// The QuickJS drain reports inline from `run_jobs_inner` (it has the job
/// count); JSC has no public job counter, so the note carries no count.
/// Gated with the backend: on a default (QuickJS-only) build nothing calls it.
#[cfg(feature = "backend-jsc")]
pub(crate) fn note_job_pump_budget_hit() {
    note_first_hit("job-pump", &JOB_PUMP_HIT, "JSC microtask checkpoint");
}

impl Context {
    /// Drain all pending jobs (promise reactions, async continuations).
    ///
    /// Runs `JS_ExecutePendingJob` in a loop until the queue is empty.
    /// Returns the number of jobs executed, or the first exception raised
    /// by a job.
    pub fn run_jobs(&self) -> Result<usize, ExceptionInfo> {
        crate::profile::inc(&crate::profile::JOBS_CALLS);
        let t = crate::profile::start();
        let r = self.run_jobs_inner();
        crate::profile::add(&crate::profile::JOBS_NS, t);
        if let Ok(n) = &r {
            crate::profile::add_n(&crate::profile::JOBS_EXECUTED, *n as u64);
        }
        r
    }

    fn run_jobs_inner(&self) -> Result<usize, ExceptionInfo> {
        self.run_jobs_inner_with(None)
    }

    /// KYVELIX-WKA55: drain pending jobs, sampling `control`'s probe between
    /// jobs. A stop verdict (Plateau/Deadline) leaves the remaining jobs queued
    /// for the next drain (fail-open, like the W716A job budget).
    ///
    /// KYVELIX-WKA108: the cadence is lane-scoped — a drain that continues the
    /// lane started by an earlier sliced eval keeps the clock (a per-drain reset
    /// would restart the interval before it ever elapses and the pump could
    /// never be sampled).
    pub fn run_jobs_sliced(
        &self,
        control: &crate::slice::SliceControl,
    ) -> Result<usize, ExceptionInfo> {
        let _ = control.begin_lane();
        self.run_jobs_inner_with(Some(control))
    }

    fn run_jobs_inner_with(
        &self,
        control: Option<&crate::slice::SliceControl>,
    ) -> Result<usize, ExceptionInfo> {
        // KYVELIX-W140A: the job pump runs arbitrary JS (promise reactions,
        // async continuations) on the runtime — enter the thread-affinity
        // guard. Same-thread reentry (a job calling back into the engine)
        // bypasses; a second thread inside the runtime is a violation.
        let _affinity = self.enter_affinity()?;
        // KYVELIX-W82A: jobs can recurse just like evals — guard this thread.
        self.refresh_stack_top();
        // KYVELIX-W716A: bound the drain (see `DEFAULT_JOB_PUMP_BUDGET_MS`).
        // Armed BEFORE the async-host pump so a bridge continuation that runs
        // a long job is covered too; the guard restores any outer deadline on
        // every return path (including the `?` below).
        let _budget = job_pump_budget().and_then(|b| self.arm_watchdog_budget(b));
        // KYVELIX-W488A: resolve any completed async host calls into JS
        // promises before draining microtasks. Fast path is one atomic load
        // when no async bridge is installed on this context.
        let _ = crate::async_host::pump_context_with(self.raw() as usize, |code, file| {
            self.eval_value_ref(code, file)
                .map(|_| ())
                .map_err(|e| e.to_string())
        });
        let mut count = 0usize;
        loop {
            // KYVELIX-WKA55: sample the plateau probe between jobs. A stop
            // verdict breaks out and leaves the remaining jobs queued.
            if let Some(c) = control {
                if c.poll_quickjs() {
                    break;
                }
            }
            // KYVELIX-W470A: JS_ExecutePendingJob returns 0 when the queue is
            // empty, so the separate JS_IsJobPending probe is redundant.
            let mut pctx: *mut crate::ffi::JSContext = std::ptr::null_mut();
            let ret = unsafe { crate::ffi::JS_ExecutePendingJob(self.raw_rt(), &mut pctx) };
            if ret < 0 {
                // Exception inside the job's context.
                if !pctx.is_null() {
                    let exc = unsafe { crate::ffi::JS_GetException(pctx) };
                    let name = prop_string(pctx, exc, "name").unwrap_or_else(|| "Error".into());
                    let message = prop_string(pctx, exc, "message").unwrap_or_default();
                    let raw_stack = prop_string(pctx, exc, "stack").unwrap_or_default();
                    unsafe { crate::ffi::JS_FreeValue(pctx, exc) };
                    // KYVELIX-W716A: a drain cut short by the watchdog is the
                    // expected fail-open path (the remaining jobs stay queued
                    // for the next drain) — say so once, not per drain.
                    if name == "InternalError" && message == "interrupted" {
                        note_first_hit(
                            "job-pump",
                            &JOB_PUMP_HIT,
                            &format!("{} jobs executed in this drain", count),
                        );
                    }
                    return Err(ExceptionInfo {
                        name,
                        message,
                        stack: Vec::new(),
                        raw_stack,
                    });
                }
                return Err(ExceptionInfo {
                    name: "Error".into(),
                    message: "pending job failed".into(),
                    stack: Vec::new(),
                    raw_stack: String::new(),
                });
            }
            if ret == 0 {
                break; // defensive: queue reported empty
            }
            count += ret as usize;
        }
        Ok(count)
    }

    /// Convenience: eval, then drain jobs. The eval result is the script
    /// completion value; promise semantics are observed via side effects or
    /// by eval'ing a probe afterwards.
    pub fn eval_and_run_jobs(
        &mut self,
        code: &str,
        filename: &str,
    ) -> Result<RemoteObject, ExceptionInfo> {
        let out = self.eval(code, filename);
        let result = out.result?;
        self.run_jobs()?;
        Ok(result)
    }
}

fn prop_string(
    ctx: *mut crate::ffi::JSContext,
    obj: crate::ffi::JSValue,
    name: &str,
) -> Option<String> {
    let c = std::ffi::CString::new(name).ok()?;
    let p = unsafe { crate::ffi::JS_GetPropertyStr(ctx, obj, c.as_ptr()) };
    if crate::ffi::js_value_get_tag(p) == crate::ffi::JS_TAG_EXCEPTION as i32 {
        unsafe {
            let e = crate::ffi::JS_GetException(ctx);
            crate::ffi::JS_FreeValue(ctx, e);
        }
        return None;
    }
    let tag = crate::ffi::js_value_get_tag(p) as i64;
    if tag == crate::ffi::JS_TAG_UNDEFINED || tag == crate::ffi::JS_TAG_NULL {
        unsafe { crate::ffi::JS_FreeValue(ctx, p) };
        return None;
    }
    let mut len: usize = 0;
    let s = unsafe { crate::ffi::js_to_cstring_len(ctx, &mut len, p) };
    let out = if s.is_null() {
        None
    } else {
        let st = unsafe {
            std::str::from_utf8_unchecked(std::slice::from_raw_parts(s.cast::<u8>(), len))
                .to_string()
        };
        unsafe { crate::ffi::JS_FreeCString(ctx, s) };
        Some(st)
    };
    unsafe { crate::ffi::JS_FreeValue(ctx, p) };
    out
}
