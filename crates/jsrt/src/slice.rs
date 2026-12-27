//! KYVELIX-WKA55 — sliced page-JS evaluation + plateau probe hook.
//!
//! ## Problem (WKA51)
//!
//! On a page whose first bundle is huge (asos: 34 scripts / 641 KB) a **single**
//! evaluation held the VM for ~18 s. The WKA27 text-plateau stop only samples
//! *between* scripts, so it never ran (`plateau_probes == 0`), and the W723A
//! 20 s navigation deadline then cut hydration mid-flight (1 566 ch vs Chrome's
//! 2 185; a 90 s deadline recovered 2 043). A long single eval defeats the
//! engine's own stop policy.
//!
//! ## Design — checkpointed slicing
//!
//! A [`SliceControl`] pairs a **native probe** with a ≤`slice`-ms cadence.
//! While one evaluation runs, the engine's interrupt watchdog polls the control
//! every `slice` ms; the probe returns:
//!
//! * [`SliceVerdict::Continue`] — keep running the **same** evaluation;
//! * [`SliceVerdict::Plateau`]  — text stopped growing: abort this eval;
//! * [`SliceVerdict::Deadline`] — a hard bound elapsed: abort this eval.
//!
//! A `Continue` never runs page code between slices — the evaluation is either
//! allowed to run on uninterrupted (so its global state is the *unsliced* one)
//! or aborted at a boundary exactly like a timeout cut. A sliced script can
//! therefore never observe a half-applied global, and no page code (timers,
//! microtasks, other scripts) runs between slices. This preserves the
//! `eval_with_timeout` / watchdog precedence: the caller's hard ceiling stays
//! the outer bound and the W716A script budget is never loosened (a `Continue`
//! can never outlive the script budget).
//!
//! The probe runs **while the engine is suspended inside the evaluation**, so
//! it MUST be cheap and MUST NOT execute page JS. It reads the host's native
//! (Rust) document arena and returns a decision. The extraction read belongs to
//! the host (`cdp`), never to `jsrt`.
//!
//! ## Contract for the cdp escalation loop (WKA41 / WKA53)
//!
//! 1. Build a probe over the target's native DOM, e.g.
//!    `|| if nav.expired() { Deadline } else if text_plateaued() { Plateau } else { Continue }`.
//! 2. `let ctl = jsrt::slice::SliceControl::new(probe);` (one per navigation).
//! 3. Replace the per-script `ky_nav_bounded_eval(ctx, code, name, left, drain)`
//!    call with
//!    `jsrt::slice::eval_sliced(ctx, code, name, Some(Duration::from_millis(left)), &ctl)`
//!    — `ceiling` keeps the W723A hard bound while the probe may stop earlier.
//!    `ctl.take_verdict()` then reports whether the lane stopped
//!    (`Plateau` / `Deadline`) so the remaining scripts can be abandoned exactly
//!    like a deadline give-up.
//! 4. `jsrt::slice::run_jobs_sliced(ctx, &ctl)` may replace a bare `run_jobs()`
//!    so the microtask pump is sampled too (QuickJS drains per-job and leaves
//!    the remainder queued on a stop; JSC drains in one C call and is bounded
//!    by the W761A watchdog).
//! 5. Publish `ctl.probe_count()` as `slice_probes` (KYVELIX-WKA108). The
//!    WKA27 `plateau_probes` counter samples *between* scripts and cannot
//!    observe an intra-eval probe, so it reads 0 even when slicing works.
//!    Do NOT call `ctl.reset()` per script: the cadence is lane-scoped (see
//!    "Lane scope" below) and a per-script reset would restart the clock
//!    before one interval ever elapses.
//!
//! ## Exact cdp call sites (KYVELIX-WKA108, cdp-owned — not edited here)
//!
//! ```text
//! // 1. one control per NAVIGATION (cdp `NavBudget`, dispatch.rs:1034)
//! nav_slice: jsrt::slice::SliceControl = jsrt::slice::SliceControl::new(Arc::new({
//!     let nav = nav.clone(); let doc = doc.clone();
//!     move || if nav.expired() { SliceVerdict::Deadline }
//!             else if text_plateaued(&doc) { SliceVerdict::Plateau }
//!             else { SliceVerdict::Continue }
//! }));
//!
//! // 2. dispatch.rs:1919 `ky_nav_bounded_eval` — the `Some(left)` arm:
//! match jsrt::slice::eval_sliced(ctx, code, name,
//!         Some(Duration::from_millis(left.max(KY_NAV_EVAL_FLOOR_MS))), &nav_slice) {
//!     SliceOutcome::Completed(v) => Ok(v),
//!     SliceOutcome::PlateauStopped | SliceOutcome::DeadlineStopped => Err(JsError::Interrupted),
//!     SliceOutcome::Exception(e) => Err(e),
//! }
//! // 3. dispatch.rs:11397-11409 (load-document) — same call on `&mut *locked.context`.
//! // 4. every microtask drain on that lane: jsrt::slice::run_jobs_sliced(ctx, &nav_slice)
//! // 5. publish  slice_probes: nav_slice.probe_count(),  slice_verdict: nav_slice.verdict()
//! //    beside `plateau_probes` (dispatch.rs:12943) and abandon the remaining
//! //    inline scripts once `nav_slice.stopped()`.
//! ```
//!
//! The lane's inline-script loop lives in the DOM shim (`native_dom::runScript`),
//! inside the load eval, so on a stop the host fn has to unwind that loop: throw
//! a private sentinel (`__kySliceStop`) that `nativeLoad` treats exactly like the
//! navigation-deadline give-up (fail closed to the frozen tier-0 text). Do NOT
//! attach slicing inside `__kyvelix_eval_script` instead: that path must keep the
//! W512A host-error envelope, and it is already covered as a nested eval of the
//! sliced outer unit.
//!
//! ## Host-fn re-entry (KYVELIX-WKA64)
//!
//! cdp does not evaluate the page's scripts on the owned `&Context` it holds:
//! `__kyvelix_eval_script` is a **host fn**, so the eval runs on a *borrowed
//! facade* (`Context { inner: None }`) whose `eval_sliced` used to degrade to a
//! plain unsliced eval — the probe was never installed and `plateau_probes`
//! stayed 0 (WKA53). A facade now resolves the runtime it actually runs on
//! through jsrt's weak runtime registry and arms the probe there. Slicing is
//! **runtime-global** (QuickJS polls one interrupt handler), so:
//!
//! * slicing the OUTERMOST eval of a lane covers every host-fn re-entry nested
//!   inside it — the inline-script loops need no call-site change of their own;
//! * a sliced eval nested inside a sliced one does NOT restart the cadence
//!   (`RuntimeInner::arm_slice`); only the outermost one installs the probe.
//!
//! With a probe that always returns `Continue` and no ceiling hit, the outcome
//! is byte-identical to `eval_with_timeout(ceiling)`; on a backend without
//! slicing support [`eval_sliced`] falls back to a bounded eval.
//!
//! ## Lane scope (KYVELIX-WKA108)
//!
//! The cadence belongs to the **lane** — one navigation's script loop plus its
//! job pump — not to one evaluation. Before WKA108 every *outermost* sliced
//! eval (and every [`run_jobs_sliced`] drain) called [`SliceControl::reset`],
//! restarting the probe clock at every script boundary. On a real page whose
//! hydration is a lane of many short scripts that means the clock never reaches
//! one full slice interval and the probe is **never called** (`probes == 0`,
//! indistinguishable from "not wired" — the WKA53/WKA108 symptom).
//!
//! Now the clock is started by the FIRST sliced unit of a lane
//! ([`SliceControl::begin_lane`], called by `arm_slice` / `run_jobs_sliced`) and
//! kept across the rest of that lane: a script that is shorter than the cadence
//! simply does not probe, but the next one does, and a `Plateau` latched in one
//! script stops the rest of the lane. [`SliceControl::reset`] still restarts a
//! lane (call it between navigations, or use a fresh control per navigation).
//!
//! [`SliceControl::probe_count`] exposes how many times a native probe actually
//! ran, so the host can publish a truthful counter (`slice_probes`) instead of
//! reusing a between-scripts sample counter that cannot observe a slice by
//! construction.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::engine::{JsContextHandle, JsError, JsValueHandle};

/// Default probe cadence: at most 2 s of page JS between probe calls.
pub const DEFAULT_SLICE_MS: u64 = 2_000;

/// What a probe returns at a slice boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SliceVerdict {
    /// Text is still growing — keep running the same evaluation.
    Continue,
    /// Text has plateaued — abort this evaluation and the remaining lane.
    Plateau,
    /// A hard bound (nav deadline / budget) elapsed — abort now.
    Deadline,
}

/// Native plateau probe (see the module docs). `Arc` so both the host and the
/// engine trampoline can hold it.
pub type SliceProbe = Arc<dyn Fn() -> SliceVerdict + Send + Sync>;

/// Result of a sliced evaluation.
#[derive(Debug)]
pub enum SliceOutcome<T, E> {
    /// Ran to completion (the probe never stopped it, no ceiling hit).
    Completed(T),
    /// The probe returned [`SliceVerdict::Plateau`]; the eval was aborted.
    PlateauStopped,
    /// The probe returned [`SliceVerdict::Deadline`] or the hard ceiling hit.
    DeadlineStopped,
    /// The script raised a JS exception (not a slice cut).
    Exception(E),
}

impl<T, E> SliceOutcome<T, E> {
    /// Map the success value, leaving the stop verdicts and the error intact.
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> SliceOutcome<U, E> {
        match self {
            SliceOutcome::Completed(v) => SliceOutcome::Completed(f(v)),
            SliceOutcome::PlateauStopped => SliceOutcome::PlateauStopped,
            SliceOutcome::DeadlineStopped => SliceOutcome::DeadlineStopped,
            SliceOutcome::Exception(e) => SliceOutcome::Exception(e),
        }
    }

    /// Map the error value, leaving the success value and verdicts intact.
    pub fn map_err<F>(self, f: impl FnOnce(E) -> F) -> SliceOutcome<T, F> {
        match self {
            SliceOutcome::Completed(v) => SliceOutcome::Completed(v),
            SliceOutcome::PlateauStopped => SliceOutcome::PlateauStopped,
            SliceOutcome::DeadlineStopped => SliceOutcome::DeadlineStopped,
            SliceOutcome::Exception(e) => SliceOutcome::Exception(f(e)),
        }
    }

    /// True when the evaluation was cut at a slice boundary (not completed and
    /// not a normal JS exception).
    pub fn is_stopped(&self) -> bool {
        matches!(
            self,
            SliceOutcome::PlateauStopped | SliceOutcome::DeadlineStopped
        )
    }
}

/// Shared slice controller: the probe plus the timing / verdict state the
/// engine's interrupt watchdog and the job pump consult. Cloneable (`Arc`) so
/// the host keeps one handle while the engine holds another.
///
/// The poll path is **lock-free** (a couple of atomic loads, plus a CAS to
/// claim each probe slot): the QuickJS interrupt trampoline calls it on every
/// backward branch, and a mutex there measurably slows all JS execution
/// (KYVELIX-W63).
#[derive(Clone)]
pub struct SliceControl {
    inner: Arc<SliceControlInner>,
}

/// `verdict` codes (0 = none, 1 = continue-latched is never stored, 2 = plateau,
/// 3 = deadline).
const VERDICT_NONE: u8 = 0;
const VERDICT_PLATEAU: u8 = 2;
const VERDICT_DEADLINE: u8 = 3;

struct SliceControlInner {
    probe: SliceProbe,
    slice_ms: i64,
    epoch: Instant,
    /// Wall-clock (ms since `epoch`) of the last probe call (or lane start).
    last_ms: AtomicI64,
    /// The verdict that stopped the current lane (`VERDICT_*`).
    verdict: AtomicU8,
    /// KYVELIX-WKA108: probe calls that actually ran (host-visible counter).
    probes: AtomicU64,
    /// KYVELIX-WKA108: `true` once a sliced unit started the current lane, so
    /// later units of the same lane keep the cadence clock and the verdict.
    lane_started: AtomicBool,
}

impl SliceControl {
    /// Build a controller with the default 2 s cadence.
    pub fn new(probe: SliceProbe) -> Self {
        Self::with_slice(probe, Duration::from_millis(DEFAULT_SLICE_MS))
    }

    /// Build a controller with an explicit cadence (a zero slice falls back to
    /// the default so a misconfiguration can never busy-probe).
    pub fn with_slice(probe: SliceProbe, slice: Duration) -> Self {
        let slice = if slice.is_zero() {
            Duration::from_millis(DEFAULT_SLICE_MS)
        } else {
            slice
        };
        Self {
            inner: Arc::new(SliceControlInner {
                probe,
                slice_ms: slice.as_millis() as i64,
                epoch: Instant::now(),
                last_ms: AtomicI64::new(0),
                verdict: AtomicU8::new(VERDICT_NONE),
                probes: AtomicU64::new(0),
                lane_started: AtomicBool::new(false),
            }),
        }
    }

    #[inline]
    fn now_ms(&self) -> i64 {
        self.inner.epoch.elapsed().as_millis() as i64
    }

    /// Start (or restart) a lane: reset the cadence clock at the first sliced
    /// unit of one navigation's script loop / job pump and clear any latched
    /// verdict. Returns `true` when THIS call started the lane, `false` when the
    /// lane was already running (the clock and verdict are then left alone).
    ///
    /// KYVELIX-WKA108: this is what `arm_slice` / [`run_jobs_sliced`] call, so
    /// the probe cadence spans a whole lane instead of restarting at every
    /// script boundary. Idempotent per lane; [`Self::reset`] restarts it.
    pub fn begin_lane(&self) -> bool {
        if self.inner.lane_started.swap(true, Ordering::AcqRel) {
            return false;
        }
        self.inner.last_ms.store(self.now_ms(), Ordering::Relaxed);
        self.inner.verdict.store(VERDICT_NONE, Ordering::Release);
        true
    }

    /// Reset the cadence clock, clear the verdict and end the current lane, so
    /// the next sliced unit starts a fresh one. Idempotent. Call it between
    /// navigations (or simply build one control per navigation).
    pub fn reset(&self) {
        self.inner.lane_started.store(false, Ordering::Release);
        let _ = self.begin_lane();
    }

    /// KYVELIX-WKA108: how many times the native probe has actually run on this
    /// control. The host publishes this as its slice-probe counter — it is the
    /// only honest measure of "did slicing fire" (a between-scripts sample
    /// counter cannot observe an intra-eval probe by construction).
    pub fn probe_count(&self) -> u64 {
        self.inner.probes.load(Ordering::Relaxed)
    }

    /// The probe cadence this controller was built with.
    pub fn slice(&self) -> Duration {
        Duration::from_millis(self.inner.slice_ms.max(0) as u64)
    }

    /// Poll for **QuickJS** semantics: returns `true` to **interrupt** the
    /// running evaluation. Once a stop verdict is latched this returns `true`
    /// for the rest of the lane. Lock-free on the hot path.
    pub fn poll_quickjs(&self) -> bool {
        if self.inner.verdict.load(Ordering::Acquire) != VERDICT_NONE {
            return true;
        }
        let now = self.now_ms();
        let last = self.inner.last_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) < self.inner.slice_ms {
            return false;
        }
        // Claim the probe slot (at most one probe per slice interval, even if
        // the trampoline races itself across threads).
        if self
            .inner
            .last_ms
            .compare_exchange(last, now, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return false;
        }
        // KYVELIX-WKA108: count every probe that actually runs.
        self.inner.probes.fetch_add(1, Ordering::Relaxed);
        match (self.inner.probe)() {
            SliceVerdict::Continue => false,
            SliceVerdict::Plateau => {
                self.inner.verdict.store(VERDICT_PLATEAU, Ordering::Release);
                true
            }
            SliceVerdict::Deadline => {
                self.inner.verdict.store(VERDICT_DEADLINE, Ordering::Release);
                true
            }
        }
    }

    /// Poll for **JSC** semantics: returns `true` to **keep running**
    /// (`false` terminates the world's script).
    pub fn poll_jsc(&self) -> bool {
        !self.poll_quickjs()
    }

    /// The verdict that stopped the current lane, if any.
    pub fn verdict(&self) -> Option<SliceVerdict> {
        match self.inner.verdict.load(Ordering::Acquire) {
            VERDICT_PLATEAU => Some(SliceVerdict::Plateau),
            VERDICT_DEADLINE => Some(SliceVerdict::Deadline),
            _ => None,
        }
    }

    /// Take (and clear) the stop verdict.
    pub fn take_verdict(&self) -> Option<SliceVerdict> {
        match self.inner.verdict.swap(VERDICT_NONE, Ordering::AcqRel) {
            VERDICT_PLATEAU => Some(SliceVerdict::Plateau),
            VERDICT_DEADLINE => Some(SliceVerdict::Deadline),
            _ => None,
        }
    }

    /// True once a stop verdict has been latched.
    pub fn stopped(&self) -> bool {
        self.inner.verdict.load(Ordering::Acquire) != VERDICT_NONE
    }
}

/// Run one evaluation under `control`'s probe cadence with a hard `ceiling`.
///
/// Backend-agnostic: dispatches to the QuickJS / JSC slicing paths and falls
/// back to a plain bounded eval elsewhere. See the module docs for the
/// semantics and the cdp contract.
pub fn eval_sliced(
    ctx: &mut dyn JsContextHandle,
    code: &str,
    filename: &str,
    ceiling: Option<Duration>,
    control: &SliceControl,
) -> SliceOutcome<Box<dyn JsValueHandle>, JsError> {
    // QuickJS: the runtime's `new_context` hands out a `QuickJsContext`.
    if let Some(c) = ctx
        .as_any()
        .downcast_ref::<crate::backends::quickjs::QuickJsContext>()
    {
        return c.eval_sliced(code, filename, ceiling, control);
    }
    // A bare QuickJS `Context` (workers own one directly).
    if let Some(c) = ctx.as_any().downcast_ref::<crate::Context>() {
        return c
            .eval_sliced(code, filename, ceiling, control)
            .map(|v| {
                Box::new(crate::backends::quickjs::QuickJsValueHandle::wrap(v))
                    as Box<dyn JsValueHandle>
            })
            .map_err(crate::classify::convert_exception);
    }
    // JavaScriptCore.
    #[cfg(feature = "backend-jsc")]
    if let Some(c) = ctx
        .as_any()
        .downcast_ref::<crate::backends::jsc::JscContext>()
    {
        return c.eval_sliced(code, filename, ceiling, control);
    }
    // Unknown backend: bounded eval, no probing (documented fallback).
    let _ = control;
    match ceiling {
        Some(t) => match ctx.eval_with_timeout(code, filename, t) {
            Ok(v) => SliceOutcome::Completed(v),
            Err(JsError::Timeout) | Err(JsError::Interrupted) => SliceOutcome::DeadlineStopped,
            Err(e) => SliceOutcome::Exception(e),
        },
        None => match ctx.eval(code, filename) {
            Ok(v) => SliceOutcome::Completed(v),
            Err(e) => SliceOutcome::Exception(e),
        },
    }
}

/// Drain pending microtasks under `control`'s probe cadence.
///
/// QuickJS drains one job at a time, so a stop leaves the remaining jobs queued
/// (the next drain resumes them — the same fail-open contract as the W716A job
/// budget). JSC drains in a single C call and cannot be sliced per job; it is
/// bounded by the W761A watchdog and probes once after the drain.
pub fn run_jobs_sliced(
    ctx: &mut dyn JsContextHandle,
    control: &SliceControl,
) -> Result<usize, JsError> {
    if let Some(c) = ctx
        .as_any()
        .downcast_ref::<crate::backends::quickjs::QuickJsContext>()
    {
        return c.run_jobs_sliced(control);
    }
    if let Some(c) = ctx.as_any().downcast_ref::<crate::Context>() {
        return c
            .run_jobs_sliced(control)
            .map_err(crate::classify::convert_exception);
    }
    #[cfg(feature = "backend-jsc")]
    if ctx
        .as_any()
        .downcast_ref::<crate::backends::jsc::JscContext>()
        .is_some()
    {
        // One C-level drain; bounded by the W761A job budget. Probe once after
        // so the caller observes a pending stop before the next unit.
        let n = ctx.run_jobs()?;
        let _ = control.poll_quickjs();
        return Ok(n);
    }
    ctx.run_jobs()
}
