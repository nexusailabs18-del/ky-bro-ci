//! KYVELIX-W127A — runtime fallback from QuickJS to V8.
//!
//! The selector (`crate::selector`) answers *which* backend a context runs
//! on and *whether* a hard failure may move it to another one. This module
//! is the runtime half of that answer: a [`FallbackRuntime`] owns the
//! primary (QuickJS) runtime handle plus a **lazily created** secondary
//! (V8) runtime handle, and on a hard failure it re-creates the context on
//! the secondary and re-installs the prelude there.
//!
//! ## Why lazy
//!
//! V8 costs ~30 MB RSS per isolate (readme.md §12 budget rows). A tab that
//! never hits a hard failure must never pay that, so the secondary runtime
//! is created on the first fallback and reused afterwards (one isolate per
//! process per fallback runtime, not one per context).
//!
//! ## Seam law (readme.md §5.0)
//!
//! Everything here speaks the engine-agnostic traits only
//! (`JsEngine` / `JsRuntimeHandle` / `JsContextHandle` / `PreludeBytecode`).
//! No QuickJS or V8 type crosses this module's boundary; the concrete
//! engines are handed in as `Arc<dyn JsEngine>`.
//!
//! The whole module is behind the `backend-v8` feature: without it there is
//! no fallback target to compile, and the default build is unchanged.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tracing::{debug, info};

use crate::classify::JsErrorClassify;
use crate::engine::{
    JsContextHandle, JsEngine, JsError, JsRuntimeHandle, JsValueHandle, PreludeBytecode,
    PreludeKey, RuntimeOptions,
};
use crate::selector::{BackendKind, ErrorKind, FallbackPolicy};

/// Engine-agnostic prelude placeholder for backends with no bytecode cache.
///
/// [`JsEngine::compile_prelude`] returns `None` for V8 (no bytecode
/// support), and [`JsEngine::install_prelude`] still wants *some*
/// `&dyn PreludeBytecode` — which V8 ignores, evaluating `source` directly.
/// This carries the source's identity so logs and cache keys stay honest.
struct SourcePrelude {
    key: PreludeKey,
    filename: String,
}

impl PreludeBytecode for SourcePrelude {
    fn key(&self) -> PreludeKey {
        self.key
    }
    fn bytecode_len(&self) -> usize {
        0
    }
    fn filename(&self) -> &str {
        &self.filename
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Which backend a [`FallbackRuntime`] context currently runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveBackend {
    /// Still on the primary (QuickJS) runtime.
    Primary,
    /// Moved to the secondary (V8) runtime after a hard failure.
    Secondary,
}

impl ActiveBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            ActiveBackend::Primary => "primary",
            ActiveBackend::Secondary => "secondary",
        }
    }
}

/// A runtime pair with runtime fallback (KYVELIX-W127A).
///
/// Primary is created eagerly (it is the engine the tab was selected for);
/// secondary is created on the first fallback and reused afterwards.
///
/// ```ignore
/// let rt = FallbackRuntime::new(
///     quickjs_engine, v8_engine, RuntimeOptions::default(),
///     FallbackPolicy::QuickJsToV8,
/// )?;
/// let mut ctx = rt.new_context()?;           // primary (QuickJS)
/// match ctx.eval(code, "page.js") {
///     Err(err) => match ErrorKind::from_js_error(&err) {
///         Some(kind) => {
///             if let Some(mut ctx2) = rt.fallback(kind, Some(prelude_src))? {
///                 ctx2.eval(code, "page.js")?;  // re-run on V8
///             }
///         }
///         None => return Err(err),           // ordinary exception: no fallback
///     },
///     Ok(v) => { /* ... */ }
/// }
/// ```
///
/// [`Self::eval_with_fallback`] is the wired-up form of that dance: it
/// classifies, consults the policy and re-runs in one call.
pub struct FallbackRuntime {
    primary_engine: Arc<dyn JsEngine>,
    secondary_engine: Arc<dyn JsEngine>,
    options: RuntimeOptions,
    policy: FallbackPolicy,
    /// Primary runtime handle — created eagerly, never replaced.
    primary: Box<dyn JsRuntimeHandle>,
    /// Secondary runtime handle — created on first fallback.
    secondary: Mutex<Option<Box<dyn JsRuntimeHandle>>>,
    /// Latched after the first fallback: later contexts come from the
    /// secondary, and no second fallback is attempted.
    fell_back: AtomicBool,
}

impl FallbackRuntime {
    /// Create a fallback runtime pair.
    ///
    /// `primary_engine` / `secondary_engine` are the engine-agnostic
    /// handles (QuickJS and V8 respectively for
    /// [`FallbackPolicy::QuickJsToV8`]). The primary runtime is created
    /// eagerly; the secondary is created lazily on the first fallback.
    pub fn new(
        primary_engine: Arc<dyn JsEngine>,
        secondary_engine: Arc<dyn JsEngine>,
        options: RuntimeOptions,
        policy: FallbackPolicy,
    ) -> Result<Self, JsError> {
        let primary = primary_engine.new_runtime(options.clone())?;
        Ok(Self {
            primary_engine,
            secondary_engine,
            options,
            policy,
            primary,
            secondary: Mutex::new(None),
            fell_back: AtomicBool::new(false),
        })
    }

    /// The active fallback policy.
    pub fn policy(&self) -> FallbackPolicy {
        self.policy
    }

    /// Has a fallback already happened on this runtime?
    pub fn fell_back(&self) -> bool {
        self.fell_back.load(Ordering::Acquire)
    }

    /// Which backend a *new* context would run on right now.
    pub fn active_backend(&self) -> ActiveBackend {
        if self.fell_back() {
            ActiveBackend::Secondary
        } else {
            ActiveBackend::Primary
        }
    }

    /// The `BackendKind` a new context would run on right now
    /// (`QuickJS` before a fallback, `V8` after).
    pub fn active_backend_kind(&self) -> BackendKind {
        if self.fell_back() {
            // The only policy that reaches this code names V8 as its
            // target; `Off` never latches.
            self.policy.target_backend().unwrap_or(BackendKind::QuickJS)
        } else {
            BackendKind::QuickJS
        }
    }

    /// Create a context on the currently-active backend.
    ///
    /// Before a fallback this is the primary (QuickJS); afterwards every
    /// new context comes from the secondary (V8), so a tab that fell back
    /// stays on the secondary for its whole life.
    pub fn new_context(&self) -> Result<Box<dyn JsContextHandle>, JsError> {
        if self.fell_back() {
            self.secondary_context()
        } else {
            self.primary.new_context()
        }
    }

    /// Create a context on the secondary runtime, creating that runtime on
    /// first use.
    ///
    /// The lock is held across the (one-time) runtime creation and the
    /// context creation: the secondary isolate is a single shared resource,
    /// and the isolate thread never calls back into this mutex, so there is
    /// no deadlock — just a short serialization on the fallback path.
    fn secondary_context(&self) -> Result<Box<dyn JsContextHandle>, JsError> {
        let mut slot = self.secondary.lock().unwrap();
        if slot.is_none() {
            let rt = self.secondary_engine.new_runtime(self.options.clone())?;
            *slot = Some(rt);
        }
        slot.as_ref()
            .expect("secondary runtime just created")
            .new_context()
    }

    /// Attempt a runtime fallback after a hard failure of `kind`.
    ///
    /// Returns `Ok(Some(ctx))` with a **fresh context on the secondary**
    /// (prelude re-installed from `prelude_source`) when the policy maps
    /// `kind` onto the secondary backend, or `Ok(None)` when:
    /// - the policy is [`FallbackPolicy::Off`],
    /// - the runtime already fell back (no double fallback),
    /// - the policy has no target for this primary backend.
    ///
    /// ## No JS state carries over
    ///
    /// The two engines cannot share objects, so the returned context is
    /// empty apart from the re-installed prelude. The caller must re-run
    /// everything the failed context had done — prelude, page scripts,
    /// and the work that hit the hard failure — from the top.
    pub fn fallback(
        &self,
        kind: ErrorKind,
        prelude_source: Option<&str>,
    ) -> Result<Option<Box<dyn JsContextHandle>>, JsError> {
        if !self.policy.is_enabled() {
            return Ok(None);
        }
        if self.fell_back() {
            // Already on the secondary: a second hard failure is reported
            // to the host as-is (no engine ping-pong).
            return Ok(None);
        }
        // Every ErrorKind is a hard failure by construction; matched
        // explicitly so a future non-fallbackable variant fails closed.
        match kind {
            ErrorKind::Deadline
            | ErrorKind::StackOverflow
            | ErrorKind::Oom
            | ErrorKind::Internal => {}
        }

        let mut ctx = self.secondary_context()?;

        // Re-install the prelude on the secondary world. V8 has no
        // bytecode cache, so this is a direct eval of the same source the
        // primary world got.
        if let Some(source) = prelude_source {
            install_source_prelude(self.secondary_engine.as_ref(), ctx.as_mut(), source)?;
            debug!("fallback prelude re-installed on secondary");
        }

        // Latch: subsequent contexts come from the secondary.
        self.fell_back.store(true, Ordering::Release);
        info!(
            "runtime fallback: {} -> {} (kind: {})",
            self.primary_engine.name(),
            self.secondary_engine.name(),
            kind.as_str()
        );
        Ok(Some(ctx))
    }

    /// Evaluate `code` on the active backend, consulting the fallback
    /// policy on a hard failure and re-running on the secondary
    /// (KYVELIX-W159A).
    ///
    /// This is the wired-up form of the doc example on [`Self`]: the
    /// classification (`JsError::classify`) and the policy check happen
    /// inside, so a real deadline / stack / OOM failure on the primary
    /// reaches the fallback decision instead of surfacing to the host
    /// as-is.
    ///
    /// - `timeout` arms the eval deadline on the primary (and on the
    ///   secondary re-run) — `None` leaves the script unbounded.
    /// - `prelude_source` is installed on the primary context before the
    ///   first eval and re-installed on the secondary by
    ///   [`Self::fallback`], so both worlds start from the same surface.
    ///
    /// Returns `Ok(Some(out))` with the value from whichever backend ran
    /// the script, or `Ok(None)` when the policy declined the fallback
    /// (off, already fell back, or no compiled target) — in which case the
    /// primary's error is returned as `Err`. An ordinary JS exception
    /// never falls back: it is reported to the host unchanged.
    ///
    /// ## No JS state carries over
    ///
    /// Same contract as [`Self::fallback`]: the secondary context is empty
    /// apart from the re-installed prelude, so `code` must be
    /// self-contained (or the caller must re-run its whole script set).
    pub fn eval_with_fallback(
        &self,
        code: &str,
        filename: &str,
        timeout: Option<std::time::Duration>,
        prelude_source: Option<&str>,
    ) -> Result<Option<FallbackEval>, JsError> {
        // Already on the secondary (a previous fallback latched): just run
        // it there, no second fallback.
        if self.fell_back() {
            let mut ctx = self.secondary_context()?;
            let value = eval_on(ctx.as_mut(), code, filename, timeout)?;
            return Ok(Some(FallbackEval {
                context: ctx,
                value,
                backend: ActiveBackend::Secondary,
                fell_back_from: None,
            }));
        }

        let mut ctx = self.primary.new_context()?;
        if let Some(source) = prelude_source {
            install_source_prelude(self.primary_engine.as_ref(), ctx.as_mut(), source)?;
        }

        let primary_err = match eval_on(ctx.as_mut(), code, filename, timeout) {
            Ok(value) => {
                return Ok(Some(FallbackEval {
                    context: ctx,
                    value,
                    backend: ActiveBackend::Primary,
                    fell_back_from: None,
                }));
            }
            Err(err) => err,
        };

        // Only a *hard* failure may move the tab onto another engine.
        let Some(kind) = primary_err.classify() else {
            return Err(primary_err);
        };
        debug!(
            "primary eval hard failure ({}): {}",
            kind.as_str(),
            primary_err
        );

        match self.fallback(kind, prelude_source)? {
            Some(mut secondary) => {
                let value = eval_on(secondary.as_mut(), code, filename, timeout)?;
                Ok(Some(FallbackEval {
                    context: secondary,
                    value,
                    backend: ActiveBackend::Secondary,
                    fell_back_from: Some(kind),
                }))
            }
            None => Err(primary_err),
        }
    }
}

/// Install a source prelude on a context through the engine-agnostic seam.
///
/// The engine-agnostic flow is `compile_prelude` → `install_prelude`, so a
/// backend with a bytecode cache (QuickJS) gets its own compiled blob and
/// a backend without one (V8) evaluates the source directly. The
/// `SourcePrelude` placeholder only has to carry the source's identity so
/// logs and cache keys stay honest for the latter.
fn install_source_prelude(
    engine: &dyn JsEngine,
    ctx: &mut dyn JsContextHandle,
    source: &str,
) -> Result<(), JsError> {
    let compiled = engine.compile_prelude(ctx, source, "prelude");
    let placeholder: Box<dyn PreludeBytecode> = Box::new(SourcePrelude {
        key: PreludeKey::of(source),
        filename: "prelude".to_string(),
    });
    let bytecode: &dyn PreludeBytecode = match &compiled {
        Some(bc) => bc.as_ref(),
        None => placeholder.as_ref(),
    };
    engine
        .install_prelude(ctx, bytecode, source)
        .map_err(JsError::Engine)?;
    Ok(())
}

/// Run one eval on `ctx`, honouring an optional deadline.
fn eval_on(
    ctx: &mut dyn JsContextHandle,
    code: &str,
    filename: &str,
    timeout: Option<std::time::Duration>,
) -> Result<Box<dyn JsValueHandle>, JsError> {
    match timeout {
        Some(t) => ctx.eval_with_timeout(code, filename, t),
        None => ctx.eval(code, filename),
    }
}

/// Outcome of [`FallbackRuntime::eval_with_fallback`].
///
/// The context is returned alongside the value because a value handle
/// borrows its context's heap (QuickJS `JsValue` holds a raw context
/// pointer): dropping the context first would dangle the value.
pub struct FallbackEval {
    /// The context the value belongs to — must outlive `value`.
    pub context: Box<dyn JsContextHandle>,
    /// The evaluated value.
    pub value: Box<dyn JsValueHandle>,
    /// Which backend ran the script.
    pub backend: ActiveBackend,
    /// The hard-failure kind that moved the work to the secondary, if any.
    pub fell_back_from: Option<ErrorKind>,
}

impl FallbackEval {
    /// Did THIS eval trigger the fallback (i.e. did the primary hard-fail
    /// and the secondary take over)? `false` when the script ran on the
    /// primary, or when the runtime was already latched onto the secondary
    /// from an earlier fallback.
    pub fn fell_back(&self) -> bool {
        self.fell_back_from.is_some()
    }

    /// Did this eval run on the secondary backend (whether or not it was
    /// the one that triggered the fallback)?
    pub fn on_secondary(&self) -> bool {
        matches!(self.backend, ActiveBackend::Secondary)
    }

    /// JSON form of the value (safe to keep after the context is dropped).
    pub fn json(&self) -> serde_json::Value {
        self.value.to_json()
    }

    /// Display form of the value.
    pub fn display(&self) -> String {
        self.value.to_display_string()
    }
}

impl std::fmt::Debug for FallbackEval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FallbackEval")
            .field("backend", &self.backend)
            .field("fell_back_from", &self.fell_back_from)
            .field("value", &self.value.to_display_string())
            .finish()
    }
}

impl std::fmt::Debug for FallbackRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FallbackRuntime")
            .field("primary", &self.primary_engine.name())
            .field("secondary", &self.secondary_engine.name())
            .field("policy", &self.policy)
            .field("fell_back", &self.fell_back())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::quickjs::QuickJsEngine;
    use crate::backends::v8::V8Engine;
    use crate::engine::RuntimeOptions;
    use std::time::Duration;

    /// QuickJS primary + V8 secondary engines, or `None` when the V8
    /// backend is not initialized in this build.
    ///
    /// KYVELIX-W255A: the skeleton (feature compiled in, native V8 not
    /// linked) never initializes, so the fallback tests below skip — they
    /// run for real as soon as the real `v8` crate lands and
    /// `V8Engine::new()` initializes the platform.
    fn pair() -> Option<(Arc<dyn JsEngine>, Arc<dyn JsEngine>)> {
        let v8 = V8Engine::new().ok()?;
        if !v8.is_initialized() {
            return None;
        }
        Some((Arc::new(QuickJsEngine), Arc::new(v8)))
    }

    /// Number-aware comparison: the V8 backend serializes every number as
    /// an f64 (`serde_json::json!(2.0)` != `json!(2)`), so compare
    /// numerically rather than structurally.
    fn as_num(v: &serde_json::Value) -> Option<f64> {
        v.as_f64()
    }

    #[test]
    fn w127a_new_context_starts_on_primary() {
        // KYVELIX-W255A: the V8 skeleton never initializes — no secondary
        // engine to exercise in this build, so the test skips until the
        // real backend lands.
        let Some((primary, secondary)) = pair() else {
            return;
        };
        let rt = FallbackRuntime::new(
            primary,
            secondary,
            RuntimeOptions::default(),
            FallbackPolicy::QuickJsToV8,
        )
        .expect("fallback runtime");
        assert_eq!(rt.active_backend(), ActiveBackend::Primary);
        assert_eq!(rt.active_backend_kind(), BackendKind::QuickJS);
        assert!(!rt.fell_back());

        let mut ctx = rt.new_context().expect("primary context");
        let out = ctx.eval("1 + 1", "probe.js").expect("eval");
        assert_eq!(as_num(&out.to_json()), Some(2.0));
    }

    #[test]
    fn w127a_policy_off_never_falls_back() {
        // KYVELIX-W255A: the V8 skeleton never initializes — no secondary
        // engine to exercise in this build, so the test skips until the
        // real backend lands.
        let Some((primary, secondary)) = pair() else {
            return;
        };
        let rt = FallbackRuntime::new(
            primary,
            secondary,
            RuntimeOptions::default(),
            FallbackPolicy::Off,
        )
        .expect("fallback runtime");
        assert!(rt
            .fallback(ErrorKind::Deadline, None)
            .expect("fallback call")
            .is_none());
        assert!(!rt.fell_back());
        assert_eq!(rt.active_backend(), ActiveBackend::Primary);
    }

    #[test]
    fn w127a_hard_failure_moves_context_to_secondary() {
        // KYVELIX-W255A: the V8 skeleton never initializes — no secondary
        // engine to exercise in this build, so the test skips until the
        // real backend lands.
        let Some((primary, secondary)) = pair() else {
            return;
        };
        let rt = FallbackRuntime::new(
            primary,
            secondary,
            RuntimeOptions::default(),
            FallbackPolicy::QuickJsToV8,
        )
        .expect("fallback runtime");

        let ctx = rt
            .fallback(ErrorKind::Oom, None)
            .expect("fallback call")
            .expect("secondary context");
        // The returned context runs on V8.
        let mut ctx = ctx;
        let out = ctx.eval("6 * 7", "probe.js").expect("v8 eval");
        assert_eq!(as_num(&out.to_json()), Some(42.0));

        // Latched: new contexts come from the secondary, no double fallback.
        assert!(rt.fell_back());
        assert_eq!(rt.active_backend(), ActiveBackend::Secondary);
        assert_eq!(rt.active_backend_kind(), BackendKind::V8);
        assert!(rt
            .fallback(ErrorKind::Deadline, None)
            .expect("fallback call")
            .is_none());
        let mut ctx2 = rt.new_context().expect("secondary context");
        let out = ctx2.eval("'v8'", "probe.js").expect("v8 eval");
        assert_eq!(out.to_json(), serde_json::json!("v8"));
    }

    #[test]
    fn w127a_prelude_reinstalled_on_secondary() {
        // KYVELIX-W255A: the V8 skeleton never initializes — no secondary
        // engine to exercise in this build, so the test skips until the
        // real backend lands.
        let Some((primary, secondary)) = pair() else {
            return;
        };
        let rt = FallbackRuntime::new(
            primary,
            secondary,
            RuntimeOptions::default(),
            FallbackPolicy::QuickJsToV8,
        )
        .expect("fallback runtime");

        let mut ctx = rt
            .fallback(ErrorKind::StackOverflow, Some("globalThis.__W127A = 1337;"))
            .expect("fallback call")
            .expect("secondary context");
        let out = ctx.eval("globalThis.__W127A", "probe.js").expect("v8 eval");
        assert_eq!(as_num(&out.to_json()), Some(1337.0));
    }

    #[test]
    fn w127a_every_error_kind_falls_back() {
        for kind in [
            ErrorKind::Deadline,
            ErrorKind::StackOverflow,
            ErrorKind::Oom,
            ErrorKind::Internal,
        ] {
            // KYVELIX-W255A: the V8 skeleton never initializes — no secondary
            // engine to exercise in this build, so the test skips until the
            // real backend lands.
            let Some((primary, secondary)) = pair() else {
                return;
            };
            let rt = FallbackRuntime::new(
                primary,
                secondary,
                RuntimeOptions::default(),
                FallbackPolicy::QuickJsToV8,
            )
            .expect("fallback runtime");
            let ctx = rt.fallback(kind, None).expect("fallback call");
            assert!(ctx.is_some(), "{kind:?} should fall back");
            assert!(rt.fell_back());
        }
    }

    // -------------------------------------------------------------------
    // KYVELIX-W159A: the wired-up path — classify, consult the policy,
    // re-run on the secondary. These drive REAL QuickJS failures through
    // the engine-agnostic seam, not hand-built `ErrorKind`s.
    // -------------------------------------------------------------------

    /// Stack guard small enough that QuickJS's C-stack check trips far
    /// below V8's own JS-stack limit. The V8 backend ignores
    /// `max_stack_size` (it only forwards `memory_limit` to
    /// `CreateParams::heap_limits`), so this is a deterministic,
    /// engine-specific hard failure: QuickJS throws
    /// `RangeError: Maximum call stack size exceeded`, V8 completes.
    const NARROW_STACK: usize = 256 * 1024;

    /// Recursion depth comfortably above QuickJS's guard under
    /// `NARROW_STACK` (~1.3k frames) and comfortably below V8's default
    /// JS-stack limit (~11k frames).
    const DEEP_RECURSION: &str = "var deepest = 0; \
         function f(n) { if (n > deepest) deepest = n; return n <= 0 ? 0 : 1 + f(n - 1); } \
         f(5000); \
         deepest";

    fn narrow_stack_options() -> RuntimeOptions {
        RuntimeOptions {
            max_stack_size: Some(NARROW_STACK),
            ..RuntimeOptions::default()
        }
    }

    #[test]
    fn w159a_real_stack_overflow_reruns_on_secondary() {
        // KYVELIX-W255A: the V8 skeleton never initializes — no secondary
        // engine to exercise in this build, so the test skips until the
        // real backend lands.
        let Some((primary, secondary)) = pair() else {
            return;
        };
        let rt = FallbackRuntime::new(
            primary,
            secondary,
            narrow_stack_options(),
            FallbackPolicy::QuickJsToV8,
        )
        .expect("fallback runtime");

        // Sanity: the primary really does hard-fail on this script (a
        // narrow QuickJS stack guard), and it classifies as a stack
        // overflow rather than an ordinary exception.
        let mut probe = rt.new_context().expect("primary context");
        let err = probe
            .eval(DEEP_RECURSION, "deep.js")
            .err()
            .expect("narrow QuickJS stack should overflow");
        assert_eq!(err.classify(), Some(ErrorKind::StackOverflow), "got: {err}");

        let out = rt
            .eval_with_fallback(DEEP_RECURSION, "deep.js", None, None)
            .expect("eval_with_fallback call")
            .expect("fallback should have run the script on V8");
        assert_eq!(out.backend, ActiveBackend::Secondary);
        assert_eq!(out.fell_back_from, Some(ErrorKind::StackOverflow));
        assert!(out.fell_back());
        // V8 has no such narrow guard, so the same script completes.
        assert_eq!(out.json(), serde_json::json!(5000.0));
        assert!(rt.fell_back());
    }

    #[test]
    fn w159a_real_deadline_reruns_on_secondary() {
        // KYVELIX-W255A: the V8 skeleton never initializes — no secondary
        // engine to exercise in this build, so the test skips until the
        // real backend lands.
        let Some((primary, secondary)) = pair() else {
            return;
        };
        let rt = FallbackRuntime::new(
            primary,
            secondary,
            RuntimeOptions::default(),
            FallbackPolicy::QuickJsToV8,
        )
        .expect("fallback runtime");

        // A compute loop the QuickJS interpreter cannot finish inside the
        // deadline but V8's JIT can — the realistic "slow engine" case.
        let code = "var s = 0; for (var i = 0; i < 3e8; i++) s += i; s";
        let out = rt
            .eval_with_fallback(code, "loop.js", Some(Duration::from_millis(750)), None)
            .expect("eval_with_fallback call")
            .expect("fallback should have run the script on V8");
        assert_eq!(out.backend, ActiveBackend::Secondary);
        assert_eq!(out.fell_back_from, Some(ErrorKind::Deadline));
        // The loop ran to completion on V8 (float accumulation, so compare
        // the magnitude rather than an exact sum).
        let sum = out.json().as_f64().expect("numeric result");
        assert!(sum > 4.0e16, "unexpected sum: {sum}");
    }

    #[test]
    fn w159a_ordinary_exception_never_falls_back() {
        // KYVELIX-W255A: the V8 skeleton never initializes — no secondary
        // engine to exercise in this build, so the test skips until the
        // real backend lands.
        let Some((primary, secondary)) = pair() else {
            return;
        };
        let rt = FallbackRuntime::new(
            primary,
            secondary,
            RuntimeOptions::default(),
            FallbackPolicy::QuickJsToV8,
        )
        .expect("fallback runtime");

        // A page's own `throw` is normal behaviour, not a hard failure.
        let err = rt
            .eval_with_fallback("throw new TypeError('page bug')", "page.js", None, None)
            .expect_err("ordinary exception must surface to the host");
        assert!(!err.is_hard_failure(), "should not classify: {err}");
        assert!(!rt.fell_back());
        assert_eq!(rt.active_backend(), ActiveBackend::Primary);

        // An in-page-caught stack overflow is invisible to the classifier:
        // the `try` consumed it before the error path was reached.
        let out = rt
            .eval_with_fallback(
                "var r = 'none'; try { (function f(){ return 1 + f(); })(); } \
                 catch (e) { r = e.name; } r",
                "page.js",
                None,
                None,
            )
            .expect("eval_with_fallback call")
            .expect("caught exception is a successful eval");
        assert_eq!(out.backend, ActiveBackend::Primary);
        assert_eq!(out.json(), serde_json::json!("RangeError"));
        assert!(!rt.fell_back());
    }

    #[test]
    fn w159a_policy_off_reports_the_primary_error() {
        // KYVELIX-W255A: the V8 skeleton never initializes — no secondary
        // engine to exercise in this build, so the test skips until the
        // real backend lands.
        let Some((primary, secondary)) = pair() else {
            return;
        };
        let rt = FallbackRuntime::new(
            primary,
            secondary,
            narrow_stack_options(),
            FallbackPolicy::Off,
        )
        .expect("fallback runtime");

        let err = rt
            .eval_with_fallback(DEEP_RECURSION, "deep.js", None, None)
            .expect_err("policy Off must report the primary error as-is");
        assert_eq!(err.classify(), Some(ErrorKind::StackOverflow));
        assert!(!rt.fell_back());
    }

    #[test]
    fn w159a_prelude_installed_on_both_worlds() {
        // KYVELIX-W255A: the V8 skeleton never initializes — no secondary
        // engine to exercise in this build, so the test skips until the
        // real backend lands.
        let Some((primary, secondary)) = pair() else {
            return;
        };
        let rt = FallbackRuntime::new(
            primary,
            secondary,
            narrow_stack_options(),
            FallbackPolicy::QuickJsToV8,
        )
        .expect("fallback runtime");

        let prelude = "globalThis.__W159A = 1337;";
        // The same script must hard-fail on the narrow QuickJS stack and
        // read the prelude global on the secondary.
        let code = "var deepest = 0; \
                    function f(n) { if (n > deepest) deepest = n; return n <= 0 ? 0 : 1 + f(n - 1); } \
                    f(5000); \
                    deepest + __W159A";
        let out = rt
            .eval_with_fallback(code, "page.js", None, Some(prelude))
            .expect("eval_with_fallback call")
            .expect("secondary context");
        assert_eq!(out.backend, ActiveBackend::Secondary);
        // The prelude reached the primary world first (the failing one)...
        assert_eq!(out.fell_back_from, Some(ErrorKind::StackOverflow));
        // ...and was re-installed on the secondary, so the re-run sees it.
        assert_eq!(out.json(), serde_json::json!(6337.0));
    }

    #[test]
    fn w159a_latched_runtime_runs_later_evals_on_secondary() {
        // KYVELIX-W255A: the V8 skeleton never initializes — no secondary
        // engine to exercise in this build, so the test skips until the
        // real backend lands.
        let Some((primary, secondary)) = pair() else {
            return;
        };
        let rt = FallbackRuntime::new(
            primary,
            secondary,
            narrow_stack_options(),
            FallbackPolicy::QuickJsToV8,
        )
        .expect("fallback runtime");

        let first = rt
            .eval_with_fallback(DEEP_RECURSION, "deep.js", None, None)
            .expect("eval_with_fallback call")
            .expect("first fallback");
        assert!(first.fell_back());
        assert!(rt.fell_back());

        // Second call: already latched, runs on the secondary with no
        // second fallback attempted.
        let second = rt
            .eval_with_fallback("6 * 7", "probe.js", None, None)
            .expect("eval_with_fallback call")
            .expect("secondary eval");
        assert_eq!(second.backend, ActiveBackend::Secondary);
        assert_eq!(second.fell_back_from, None);
        assert!(!second.fell_back());
        assert!(second.on_secondary());
        assert_eq!(second.json(), serde_json::json!(42.0));
    }
}
