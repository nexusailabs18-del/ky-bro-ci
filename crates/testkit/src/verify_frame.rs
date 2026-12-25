//! KYVELIX-W763A: **frame-realm performance gate** for
//! `kyvelix-gate-runner verify`.
//!
//! Why this gate exists
//! --------------------
//! W759A §11 found that a pin which passed every existing gate was **3.3×
//! slower** at creating iframes than the pin before it:
//!
//! | arm | cache ON (default) |
//! |---|---|
//! | before `eb47e688` | 3837 / 4035 / 4281 / 4628 ms for 20 `about:blank` iframes |
//! | after `a2f497c5` | **13222 / 13263 / 13351 / 13762 / 13871 ms** |
//!
//! ≈ **690 ms per frame realm vs ≈200 ms before**, and the regression existed
//! *only* on the cached-bytecode install path (`KYVELIX_PRELUDE_CACHE=0` was
//! back to the old cost, so the added page JS was not the direct cost — the
//! transformed cached prelude was expensive to install per realm). It tripped
//! W716A's frame-script budget in WPT and turned two charset tests into
//! `Regression` entries, but no release gate measured frame creation at all.
//!
//! The gate
//! --------
//! Two embedded fixtures ([`crate::verify_probe`]): a **20-iframe page** that
//! appends `about:blank` iframes from one timer callback (the W759A measurement
//! shape) and a **plain page** with the same skeleton and no iframes. Per
//! repetition, on a freshly spawned engine:
//!
//! * engine-side `performance.now()` total for the 20 appends,
//! * **per-realm** cost = total ÷ iframes (the W759A unit),
//! * the per-iframe delta median (reported; the engine may create realms
//!   lazily, so total ÷ n is the gating metric),
//! * driver-side evaluate wall time (cross-check that the engine's own clock is
//!   not lying),
//! * the plain-page navigation time (so "the whole engine got slow" is not
//!   misattributed to frames).
//!
//! Budgets (scaled linearly when `--frame-iframes` is not 20): 20-iframe total
//! **≤9000 ms**, per realm **≤400 ms**, plain page **≤2000 ms**. Measured
//! envelopes are in the [`DEFAULT_FRAME_TOTAL_BUDGET_MS`] doc: the healthy pin
//! is 222–256 ms/realm (4.9–6.0 s), the regressed pin 856–881 ms/realm
//! (15.1–17.9 s), so both frame checks fail the regression by ≈2×. A
//! `KYVELIX_PRELUDE_CACHE=0` arm is measured in the full profile as *evidence*
//! (it separates "install path" from "page JS") and is reported, not gated.
//!
//! The **default** profile is the gate. The **tight** variant
//! (`--frame-budget-ms 5000 --frame-per-realm-ms 250`) is a **diagnostic /
//! stress** profile, not a gate (WKA90): its two budget checks are printed and
//! recorded but can never fail the run. See [`FrameGateConfig::is_diagnostic`]
//! and the [`TIGHT_FRAME_PER_REALM_BUDGET_MS`] doc for the load evidence.
//!
//! Budget consistency (WKA79)
//! --------------------------
//! The two frame budgets are **coupled**: a healthy host measures ≈225–230
//! ms/realm, so 20 realms is ≈4600 ms. The W763A-scoped tight *total* of
//! 4500 ms was therefore **below** `per_realm × frames` (250 × 20 = 5000): the
//! per-realm check passed while the total check failed, which made `verify`
//! return rc=1 on a **healthy quiet host 5 times in 6** (WKA78). The bug class
//! is a total budget that can silently become impossible, so the fix is
//! structural, not just numeric:
//!
//! * the totals are **derived** from the per-realm budgets
//!   ([`DEFAULT_FRAME_TOTAL_BUDGET_MS`] = 400 × 20 + 1000 = 9000,
//!   [`TIGHT_FRAME_TOTAL_BUDGET_MS`] = 250 × 20 = 5000), and
//! * the gating total is **floored** at [`total_budget_floor`] in
//!   [`effective_total_budget_ms`], so even an explicit
//!   `--frame-budget-ms 4500 --frame-per-realm-ms 250` cannot gate more
//!   strictly than the per-realm check it is paired with.
//!
//! A realm-count change now moves both budgets by the same factor, and the
//! floor makes an inconsistent command line merely conservative, never
//! self-contradictory.
//!
//! Tight is diagnostic, the default is the gate (WKA90)
//! ---------------------------------------------------
//! WKA79 kept the tight *per-realm* at 250 as a gate and only fixed the total.
//! WKA85 then measured **266–277 ms/realm at load 5–6** on a healthy pin and an
//! A/B showed the *pre-fix* artifact failing identically, i.e. the number, not
//! the pin, was the problem. WKA90 swept the tight profile across load bands
//! (see [`TIGHT_FRAME_PER_REALM_BUDGET_MS`]): a healthy host is 228 ms/realm on
//! a quiet window (WKA78) but **267–398 ms/realm at load 6–9**. 250 therefore
//! sits *inside* the load-noise band and fails healthy code most of the time on
//! a shared host — it cannot be a gate. Worse, a value with real headroom at
//! load ≤8 (≈440 ms) would be *looser* than the default 400, so "raising tight"
//! is meaningless. The honest fix is a demotion: **the default profile is the
//! gate; the tight profile is a diagnostic stress probe** whose budget checks
//! are reported but never contribute to the verdict ([`FrameGateConfig::is_diagnostic`]).
//! The WKA79 structural rule still holds for *both* profiles (the total can
//! never gate tighter than `per_realm × frames`), and the default gate still
//! fails WKA58's 1081–1383 ms/realm regression by 2.7–3.5×.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::harness::{median_f64, CdpClient, EngineProcess};
use crate::verify::Check;
use crate::verify_probe::{helper_call_expr, open_target_at, ProbeServer};

/// Wave tag written into the JSON.
pub const FRAME_WAVE: &str = "W763A";

/// The frame count the budgets are quoted at (W759A measured 20).
pub const REFERENCE_IFRAMES: usize = 20;

pub const DEFAULT_FRAME_IFRAMES: usize = REFERENCE_IFRAMES;
pub const SMOKE_FRAME_IFRAMES: usize = 10;
pub const DEFAULT_FRAME_REPS: usize = 3;
pub const SMOKE_FRAME_REPS: usize = 2;

/// Fixed overhead added on top of `per_realm × frames` when the **default**
/// total budget is derived (WKA79). It covers the things that do not scale with
/// the realm count: page-side loop setup, the 50 ms poll granularity the driver
/// uses to observe completion, and eval-wall/engine-clock skew.
pub const FRAME_TOTAL_FIXED_OVERHEAD_MS: f64 = 1000.0;

/// 20-iframe page budget (ms), **derived** from the per-realm budget so the two
/// can never contradict each other (WKA79 — the actual bug class):
///
/// ```text
/// default total = per_realm(default) × frames + fixed overhead
///               = 400 × 20 + 1000                        = 9000 ms
/// ```
///
/// 9000 ms is 1.125× the 20 × 400 = 8000 ms worst case the per-realm gate
/// already permits, i.e. 12.5 % headroom, which keeps the historical evidence
/// intact:
///
/// | pin | cache-ON total | per realm |
/// |---|---|---|
/// | before `eb47e688` (healthy) | 4899 / 5120 / 6028 ms | 222–256 ms |
/// | newest available `af97bcf7` | **15114 / 17626 / 17882 ms** | **856–881 ms** |
///
/// It still fails the regressed pin by ≈1.7× and passes the healthy one by
/// ≈1.5–1.8×. This is the **gate** budget; the tight variant
/// (`--frame-budget-ms 5000` / `--frame-per-realm-ms 250`) is a *diagnostic*
/// stress profile, not a gate (WKA90).
pub const DEFAULT_FRAME_TOTAL_BUDGET_MS: f64 =
    DEFAULT_FRAME_PER_REALM_BUDGET_MS * REFERENCE_IFRAMES as f64 + FRAME_TOTAL_FIXED_OVERHEAD_MS;

/// The **diagnostic** tight variant, derived exactly from the tight per-realm
/// budget so the total can never be stricter than `per_realm × frames` (the
/// WKA79 structural rule, which still holds for this profile):
///
/// ```text
/// tight total = per_realm(tight) × frames = 250 × 20 = 5000 ms
/// ```
///
/// **This profile is diagnostic, not a gate (WKA90).** Its two budget checks are
/// printed and recorded but never fail the run. History: WKA79 raised the total
/// from 4500 → 5000 so it could not contradict the 250 per-realm check, but
/// 250 was still a *gate*. WKA85 measured 266–277 ms/realm at load 5–6 on a
/// **healthy** pin (A/B: the pre-fix artifact failed identically ⇒ the number,
/// not the pin), and WKA90's load sweep found 228 ms/realm on a quiet window but
/// 267–398 ms/realm at load 6–9. 250 therefore sits inside the load-noise band.
pub const TIGHT_FRAME_TOTAL_BUDGET_MS: f64 =
    TIGHT_FRAME_PER_REALM_BUDGET_MS * REFERENCE_IFRAMES as f64;
/// Per-frame-realm budget (ms). W763A measured 222–256 ms on the healthy pin
/// and 856–881 ms on the regressed one; 400 ms is the discriminator (W759A saw
/// ≈202 vs ≈690 on its host). **This is the gating per-realm budget.**
pub const DEFAULT_FRAME_PER_REALM_BUDGET_MS: f64 = 400.0;
/// The **diagnostic** tight per-realm stress target (not a gate, WKA90).
///
/// | host / load1 | tight per-realm | source |
/// |---|---|---|
/// | quiet window, load 2.6–4.5 | 217–237 ms (≈228) | WKA78 |
/// | load 5.0–6.3 | 266–277 ms | WKA85 |
/// | load 6.0 / 6.8 / 7.0 / 7.2 | 239 / 284 / 281 / 267 ms | WKA90 |
/// | load 8.1 | 367 ms | WKA90 |
/// | load 9.3 | 398 ms | WKA90 |
///
/// A healthy host crosses 250 as soon as load exceeds ~5, so 250 cannot be a
/// gate on a shared host; and any value with real headroom at load ≤8 (≈440 ms)
/// is looser than the 400 ms default, so "raising tight" would be meaningless.
/// Hence: the default profile gates, this profile only reports. A config is
/// treated as diagnostic when its per-realm budget is **≤ this value**
/// ([`FrameGateConfig::is_diagnostic`]).
pub const TIGHT_FRAME_PER_REALM_BUDGET_MS: f64 = 250.0;
/// Plain-page (nav → ready) budget, generous: it only has to prove that a page
/// with no frames is not itself slow.
pub const DEFAULT_PLAIN_BUDGET_MS: f64 = 2000.0;
/// Default backend (QuickJS is the extraction/perf default; W759A measured the
/// default path).
pub const DEFAULT_FRAME_ENGINE: &str = "quickjs";

/// Env a frame arm must not inherit (extraction mode strips the realm/CSS
/// surface this gate measures).
pub const FRAME_UNSET_BASE: &[&str] = &[
    "KYVELIX_EXTRACTION_MODE",
    "KYVELIX_EXTRACTION_JSC",
    "KYVELIX_NAV_DEADLINE_MS",
];

#[derive(Debug, Clone)]
pub struct FrameGateConfig {
    pub iframes: usize,
    pub reps: usize,
    pub engine: String,
    pub total_budget_ms: f64,
    pub per_realm_budget_ms: f64,
    pub plain_budget_ms: f64,
    /// Measure the `KYVELIX_PRELUDE_CACHE=0` arm too (full profile: evidence
    /// for the install-path attribution — reported, never gated).
    pub cache_off_arm: bool,
    pub quiet: bool,
}

impl Default for FrameGateConfig {
    fn default() -> Self {
        Self {
            iframes: DEFAULT_FRAME_IFRAMES,
            reps: DEFAULT_FRAME_REPS,
            engine: DEFAULT_FRAME_ENGINE.to_string(),
            total_budget_ms: DEFAULT_FRAME_TOTAL_BUDGET_MS,
            per_realm_budget_ms: DEFAULT_FRAME_PER_REALM_BUDGET_MS,
            plain_budget_ms: DEFAULT_PLAIN_BUDGET_MS,
            cache_off_arm: true,
            quiet: false,
        }
    }
}

impl FrameGateConfig {
    pub fn smoke() -> Self {
        Self {
            iframes: SMOKE_FRAME_IFRAMES,
            reps: SMOKE_FRAME_REPS,
            cache_off_arm: false,
            ..Self::default()
        }
    }

    /// The **gating** total budget for the configured frame count: the requested
    /// total scaled to `iframes`, floored at [`total_budget_floor`] so the total
    /// check can never be stricter than the paired per-realm check (WKA79).
    pub fn effective_budget_ms(&self) -> f64 {
        effective_total_budget_ms(self.iframes, self.total_budget_ms, self.per_realm_budget_ms)
    }

    /// The *requested* total budget for the configured frame count (linear in
    /// the frame count, quoted at [`REFERENCE_IFRAMES`]), before the WKA79 floor.
    /// Kept separate so `--frame-budget-ms` parsing/scaling stays observable;
    /// [`Self::effective_budget_ms`] is what the gate evaluates.
    pub fn budget_ms(&self) -> f64 {
        total_budget_for(self.iframes, self.total_budget_ms)
    }

    /// Whether this configuration is the **diagnostic / stress** profile rather
    /// than a gate (WKA90).
    ///
    /// True when the requested per-realm budget is **≤ the tight stress target**
    /// ([`TIGHT_FRAME_PER_REALM_BUDGET_MS`], 250 ms). The shipped tight profile
    /// (`--frame-budget-ms 5000 --frame-per-realm-ms 250`) is therefore a
    /// diagnostic: its `frames-budget` and `per-realm-budget` checks are printed
    /// and recorded but never fail the run. The accumulated load evidence shows
    /// 250 cannot be a gate — a healthy pin measures 239–398 ms/realm once load
    /// reaches 6 (see [`TIGHT_FRAME_PER_REALM_BUDGET_MS`]).
    ///
    /// A per-realm **> 250** (e.g. the default 400, or a deliberate 300) is a
    /// real gate — a reviewer who asks for a stricter-than-default budget still
    /// gets a verdict. Only the stress profile is demoted, and only its *budget*
    /// checks; `arm-completed` (a crashed/empty arm) and `plain-page` (the whole
    /// engine is slow) still gate in every profile.
    pub fn is_diagnostic(&self) -> bool {
        self.per_realm_budget_ms <= TIGHT_FRAME_PER_REALM_BUDGET_MS
    }
}

/// Scale the 20-iframe budget to `iframes`.
pub fn total_budget_for(iframes: usize, total_budget_ms: f64) -> f64 {
    let n = iframes.max(1) as f64;
    total_budget_ms * n / REFERENCE_IFRAMES as f64
}

/// The smallest total budget consistent with the per-realm gate:
/// `per_realm × frames` (WKA79).
///
/// A healthy host costs ≈225–230 ms/realm, so any total below this floor is
/// *arithmetically* guaranteed to fail a host whose per-realm check passes — the
/// WKA78 defect (tight total 4500 < 250 × 20 = 5000, 5 spurious FAILs in 6).
pub fn total_budget_floor(iframes: usize, per_realm_budget_ms: f64) -> f64 {
    per_realm_budget_ms * iframes.max(1) as f64
}

/// The effective gating total budget: the requested total scaled to `iframes`,
/// **raised to** [`total_budget_floor`] (WKA79).
///
/// For the shipped profiles this is a no-op on the default
/// (`9000 ≥ 8000`) and the decisive fix on the tight variant
/// (`5000 = 5000`); for an explicit command line it makes
/// `--frame-budget-ms 4500 --frame-per-realm-ms 250` behave as 5000 instead of
/// reporting a healthy host as broken.
pub fn effective_total_budget_ms(
    iframes: usize,
    requested_total_ms: f64,
    per_realm_budget_ms: f64,
) -> f64 {
    total_budget_for(iframes, requested_total_ms)
        .max(total_budget_floor(iframes, per_realm_budget_ms))
}

// ===========================================================================
// Measurements
// ===========================================================================

/// One repetition of the frame-heavy page.
#[derive(Debug, Clone, Default)]
pub struct FrameRep {
    /// Frames the page actually created (must equal the requested count).
    pub n: usize,
    /// Engine-side `performance.now()` total for the append loop.
    pub total_ms: f64,
    /// Engine-side total ÷ frames (the W759A unit).
    pub per_realm_ms: f64,
    /// Driver-side wall time of the `Runtime.evaluate` round trip.
    pub eval_wall_ms: f64,
    /// Median per-iframe append delta (reported only).
    pub median_delta_ms: f64,
    pub deltas: Vec<f64>,
}

/// One arm (one engine configuration) of the gate.
#[derive(Debug, Clone)]
pub struct FrameArm {
    pub label: String,
    pub cache_on: bool,
    pub reps: Vec<FrameRep>,
    pub median_total_ms: f64,
    pub median_per_realm_ms: f64,
    pub median_delta_ms: f64,
    pub error: Option<String>,
}

impl FrameArm {
    pub fn usable(&self) -> bool {
        self.error.is_none() && !self.reps.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct FrameGateReport {
    pub iframes: usize,
    pub reps: usize,
    pub engine: String,
    pub arms: Vec<FrameArm>,
    /// Plain-page navigation time (ms) — median of the plain arm's reps.
    pub plain_nav_ms: f64,
    pub budget_ms: f64,
    pub per_realm_budget_ms: f64,
    pub plain_budget_ms: f64,
    /// `KYVELIX_PRELUDE_CACHE=0` arm total (evidence, not gated).
    pub cache_off_total_ms: Option<f64>,
    /// WKA90: this run used the **diagnostic / stress** profile, so its budget
    /// checks are reported but never gate (the `frames-budget` /
    /// `per-realm-budget` checks carry `pass == true` whenever the arm
    /// completed). `arm-completed` and `plain-page` still gate in every profile.
    pub diagnostic: bool,
    pub checks: Vec<Check>,
}

impl FrameGateReport {
    /// The overall verdict: every check passed. In the diagnostic profile the
    /// two *budget* checks are recorded as passing on a valid arm (see
    /// [`FrameGateConfig::is_diagnostic`]), so this can only fail on a real
    /// problem (`arm-completed` / `plain-page`), never on a load-inflated budget.
    pub fn pass(&self) -> bool {
        !self.checks.is_empty() && self.checks.iter().all(|c| c.pass)
    }

    pub fn failures(&self) -> Vec<String> {
        self.checks
            .iter()
            .filter(|c| !c.pass)
            .map(|c| format!("frame-realms {}: {}", c.name, c.detail))
            .collect()
    }

    /// The cache-ON arm (the gated one).
    pub fn primary(&self) -> Option<&FrameArm> {
        self.arms.iter().find(|a| a.cache_on)
    }
}

fn chk(name: &str, pass: bool, detail: String) -> Check {
    Check {
        name: name.to_string(),
        pass,
        detail,
    }
}

/// Parse one `frameGateRun(n)` payload.
pub fn parse_frame_rep(v: &Value, eval_wall_ms: f64) -> FrameRep {
    let n = v.get("n").and_then(Value::as_f64).unwrap_or(0.0).max(0.0) as usize;
    let total = v.get("total").and_then(Value::as_f64).unwrap_or(0.0);
    let per = v
        .get("perRealm")
        .and_then(Value::as_f64)
        .unwrap_or(if n > 0 { total / n as f64 } else { 0.0 });
    let deltas: Vec<f64> = v
        .get("deltas")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default();
    FrameRep {
        n,
        total_ms: total,
        per_realm_ms: per,
        eval_wall_ms,
        median_delta_ms: median_f64(&deltas),
        deltas,
    }
}

/// Aggregate the repetitions of one arm into medians.
pub fn summarize_arm(
    label: String,
    cache_on: bool,
    reps: Vec<FrameRep>,
    error: Option<String>,
) -> FrameArm {
    let totals: Vec<f64> = reps.iter().map(|r| r.total_ms).collect();
    let per: Vec<f64> = reps.iter().map(|r| r.per_realm_ms).collect();
    let deltas: Vec<f64> = reps.iter().map(|r| r.median_delta_ms).collect();
    FrameArm {
        label,
        cache_on,
        median_total_ms: median_f64(&totals),
        median_per_realm_ms: median_f64(&per),
        median_delta_ms: median_f64(&deltas),
        reps,
        error,
    }
}

/// Evaluate the gate checks. Pure (no I/O) so the W759A numbers can be replayed
/// in unit tests.
pub fn build_frame_report(
    cfg: &FrameGateConfig,
    arms: Vec<FrameArm>,
    plain_nav_ms: f64,
    plain_error: Option<String>,
) -> FrameGateReport {
    let mut checks: Vec<Check> = Vec::new();
    // WKA79: gate on the *effective* total — the requested budget floored at
    // `per_realm × frames` — so the total check can never contradict the
    // per-realm check. `requested` is only used to explain a floor in the detail.
    let requested_budget = cfg.budget_ms();
    let budget = cfg.effective_budget_ms();
    let floor_note = if budget > requested_budget + 1e-9 {
        format!(
            " · floored from {:.0} (WKA79: ≥ per_realm × frames)",
            requested_budget
        )
    } else {
        String::new()
    };
    let primary = arms.iter().find(|a| a.cache_on).cloned();
    let all_ok = !arms.is_empty() && arms.iter().all(|a| a.usable());
    // WKA90: the tight/stress profile is a diagnostic — its two budget checks
    // are reported but never gate. `arm-completed` and `plain-page` still gate.
    let diagnostic = cfg.is_diagnostic();

    checks.push(chk("arm-completed", all_ok, {
        let broken: Vec<String> = arms
            .iter()
            .filter(|a| !a.usable())
            .map(|a| {
                format!(
                    "{}: {}",
                    a.label,
                    a.error
                        .clone()
                        .unwrap_or_else(|| "no repetitions".to_string())
                )
            })
            .collect();
        if broken.is_empty() {
            format!(
                "{} arm(s) × {} rep(s) × {} frames",
                arms.len(),
                cfg.reps,
                cfg.iframes
            )
        } else {
            format!("incomplete: {}", broken.join("; "))
        }
    }));

    let (frames_pass, frames_detail) = match &primary {
        Some(a) if a.usable() => {
            let within = a.median_total_ms <= budget;
            let reps_str = a
                .reps
                .iter()
                .map(|r| format!("{:.0}", r.total_ms))
                .collect::<Vec<_>>()
                .join("/");
            let detail = if diagnostic {
                format!(
                    "{}·{} iframes med {:.0} ms · target ≤{:.0}{} {} (diagnostic, NOT gated — default profile gates) · reps {}",
                    cfg.engine,
                    cfg.iframes,
                    a.median_total_ms,
                    budget,
                    floor_note,
                    if within { "within" } else { "OVER" },
                    reps_str
                )
            } else {
                format!(
                    "{}·{} iframes med {:.0} ms (≤{:.0}{}) · reps {}",
                    cfg.engine, cfg.iframes, a.median_total_ms, budget, floor_note, reps_str
                )
            };
            // Diagnostic: a valid arm never fails the budget check.
            (diagnostic || within, detail)
        }
        Some(a) => (
            false,
            format!(
                "{} failed: {}",
                a.label,
                a.error.clone().unwrap_or_default()
            ),
        ),
        None => (false, "no cache-ON arm was measured".to_string()),
    };
    checks.push(chk("frames-budget", frames_pass && all_ok, frames_detail));

    let (per_pass, per_detail) = match &primary {
        Some(a) if a.usable() => {
            let within = a.median_per_realm_ms <= cfg.per_realm_budget_ms;
            let detail = if diagnostic {
                format!(
                    "per realm med {:.0} ms · target ≤{:.0} {} (diagnostic, NOT gated — default profile gates) · append-delta med {:.0} ms · eval wall med {:.0} ms",
                    a.median_per_realm_ms,
                    cfg.per_realm_budget_ms,
                    if within { "within" } else { "OVER" },
                    a.median_delta_ms,
                    median_f64(&a.reps.iter().map(|r| r.eval_wall_ms).collect::<Vec<_>>())
                )
            } else {
                format!(
                    "per realm med {:.0} ms (≤{:.0}) · append-delta med {:.0} ms · eval wall med {:.0} ms",
                    a.median_per_realm_ms,
                    cfg.per_realm_budget_ms,
                    a.median_delta_ms,
                    median_f64(&a.reps.iter().map(|r| r.eval_wall_ms).collect::<Vec<_>>())
                )
            };
            (diagnostic || within, detail)
        }
        _ => (false, "no cache-ON arm was measured".to_string()),
    };
    checks.push(chk("per-realm-budget", per_pass && all_ok, per_detail));

    checks.push(chk(
        "plain-page",
        plain_error.is_none() && plain_nav_ms <= cfg.plain_budget_ms,
        match &plain_error {
            Some(e) => format!("plain page failed: {}", e),
            None => format!(
                "plain page nav→ready {:.0} ms (≤{:.0})",
                plain_nav_ms, cfg.plain_budget_ms
            ),
        },
    ));

    let cache_off_total_ms = arms
        .iter()
        .find(|a| !a.cache_on && a.usable())
        .map(|a| a.median_total_ms);

    FrameGateReport {
        iframes: cfg.iframes,
        reps: cfg.reps,
        engine: cfg.engine.clone(),
        arms,
        plain_nav_ms,
        budget_ms: budget,
        per_realm_budget_ms: cfg.per_realm_budget_ms,
        plain_budget_ms: cfg.plain_budget_ms,
        cache_off_total_ms,
        diagnostic,
        checks,
    }
}

// ===========================================================================
// Runner
// ===========================================================================

/// Open a fresh target at the fixture (see
/// [`crate::verify_probe::open_target_at`]): `(target, session, nav→ready ms)`.
async fn open_page(cdp: &mut CdpClient, url: &str) -> Result<(String, String, f64)> {
    open_target_at(cdp, url).await
}

/// Evaluate `expr` (awaiting a promise) on an open page, returning the value
/// and the driver-side wall time.
async fn eval_page(cdp: &mut CdpClient, session: &str, expr: &str) -> Result<(Value, f64)> {
    let t0 = Instant::now();
    let resp = cdp
        .call(
            "Runtime.evaluate",
            json!({
                "expression": expr,
                "awaitPromise": true,
                "returnByValue": true
            }),
            Some(session),
        )
        .await?;
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    if let Some(ex) = resp.get("exceptionDetails") {
        anyhow::bail!("evaluate threw: {}", ex);
    }
    let value = resp
        .get("result")
        .and_then(|r| r.get("value"))
        .cloned()
        .context("evaluate returned no value (returnByValue)")?;
    Ok((value, ms))
}

/// A synchronous `Runtime.evaluate` (`awaitPromise` off) — used for the polls
/// that watch a long page-side run.
async fn eval_sync(cdp: &mut CdpClient, session: &str, expr: &str) -> Result<Value> {
    let resp = cdp
        .call(
            "Runtime.evaluate",
            json!({ "expression": expr, "returnByValue": true }),
            Some(session),
        )
        .await?;
    if let Some(ex) = resp.get("exceptionDetails") {
        anyhow::bail!("evaluate threw: {}", ex);
    }
    resp.get("result")
        .and_then(|r| r.get("value"))
        .cloned()
        .context("evaluate returned no value (returnByValue)")
}

/// Drive one frame-heavy repetition: **start the run, then poll** the page.
///
/// The run cannot be one `awaitPromise` evaluate: 20 frame realms at the
/// post-regression cost take ≈13.2–13.9 s (W759A) and cdp's
/// `settle_eval_state` caps an awaited promise at **10 s**, so the engine would
/// answer `TimeoutError: Execution timed out` and the gate would lose the
/// number it exists to report. `frameGateStart(n)` returns immediately, the page
/// publishes `{done, n, total, perRealm, deltas}`, and the driver polls it.
/// The returned wall time spans start → observed completion.
async fn run_frames(cdp: &mut CdpClient, session: &str, iframes: usize) -> Result<(Value, f64)> {
    let start_expr = helper_call_expr("frameGateStart", &iframes.to_string());
    let _ = eval_sync(cdp, session, &start_expr).await?;
    let started = Instant::now();
    let budget = Duration::from_secs(180);
    loop {
        if started.elapsed() > budget {
            anyhow::bail!(
                "the {}-iframe run did not finish within {} s",
                iframes,
                budget.as_secs()
            );
        }
        let v = eval_sync(cdp, session, "frameGatePoll()").await?;
        if v.get("done").and_then(Value::as_bool).unwrap_or(false) {
            if let Some(err) = v.get("error").and_then(Value::as_str) {
                anyhow::bail!("the fixture reported {}", err);
            }
            return Ok((v, started.elapsed().as_secs_f64() * 1000.0));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// One arm: `reps` repetitions of the frame-heavy page on ONE engine process.
async fn run_arm(
    cfg: &FrameGateConfig,
    bin: &str,
    port: u16,
    server: &ProbeServer,
    cache_on: bool,
) -> FrameArm {
    let label = if cache_on {
        format!("{}·cache-on", cfg.engine)
    } else {
        format!("{}·cache-off", cfg.engine)
    };
    // The cache-off arm sets the variable; the cache-on arm unsets it, so the
    // reviewer's shell cannot pick the arm.
    let cache_env: Vec<(&str, &str)> = if cache_on {
        Vec::new()
    } else {
        vec![("KYVELIX_PRELUDE_CACHE", "0")]
    };
    let mut unset: Vec<&str> = FRAME_UNSET_BASE.to_vec();
    if cache_on {
        unset.push("KYVELIX_PRELUDE_CACHE");
    }
    let args_vec: Vec<&str> = vec!["--js-backend", cfg.engine.as_str(), "--log-level", "warn"];
    let mut proc = match EngineProcess::spawn_with_env(bin, port, &args_vec, &cache_env, &unset) {
        Ok(p) => p,
        Err(e) => {
            return summarize_arm(label, cache_on, Vec::new(), Some(format!("spawn: {:#}", e)));
        }
    };
    let mut cdp = match CdpClient::connect(&proc.ws_url).await {
        Ok(c) => c,
        Err(e) => {
            proc.kill();
            return summarize_arm(
                label,
                cache_on,
                Vec::new(),
                Some(format!("connect: {:#}", e)),
            );
        }
    };
    // The frame loop itself can take >10 s on a regressed pin (W759A: 13.2 s),
    // so every CDP budget here must exceed it: a wedged engine is caught by the
    // per-command total timeout instead of being mistaken for a fast page.
    cdp.set_timeouts(Duration::from_secs(45), Duration::from_secs(90));
    let url = server.url("/frames.html");
    let mut reps: Vec<FrameRep> = Vec::new();
    let mut error: Option<String> = None;
    for r in 0..cfg.reps.max(1) {
        let (target, session, _nav_ms) = match open_page(&mut cdp, &url).await {
            Ok(v) => v,
            Err(e) => {
                error = Some(format!("rep {}: {:#}", r + 1, e));
                break;
            }
        };
        let outcome = run_frames(&mut cdp, &session, cfg.iframes).await;
        let _ = cdp
            .call("Target.closeTarget", json!({ "targetId": target }), None)
            .await;
        match outcome {
            Ok((value, wall)) => {
                let rep = parse_frame_rep(&value, wall);
                if !cfg.quiet {
                    println!(
                        "[verify] frame arm {} rep {}: {} frames · total {:.0} ms · per realm {:.0} ms · eval wall {:.0} ms",
                        label,
                        r + 1,
                        rep.n,
                        rep.total_ms,
                        rep.per_realm_ms,
                        rep.eval_wall_ms
                    );
                }
                if rep.n != cfg.iframes {
                    error = Some(format!(
                        "rep {}: page created {} of {} frames",
                        r + 1,
                        rep.n,
                        cfg.iframes
                    ));
                    break;
                }
                reps.push(rep);
            }
            Err(e) => {
                error = Some(format!("rep {}: {:#}", r + 1, e));
                break;
            }
        }
    }
    proc.kill();
    summarize_arm(label, cache_on, reps, error)
}

/// The plain control page: nav → ready on a page with no iframes.
async fn run_plain(
    cfg: &FrameGateConfig,
    bin: &str,
    port: u16,
    server: &ProbeServer,
) -> (f64, Option<String>) {
    let mut unset: Vec<&str> = FRAME_UNSET_BASE.to_vec();
    unset.push("KYVELIX_PRELUDE_CACHE");
    let args_vec: Vec<&str> = vec!["--js-backend", cfg.engine.as_str(), "--log-level", "warn"];
    let mut proc = match EngineProcess::spawn_with_env(bin, port, &args_vec, &[], &unset) {
        Ok(p) => p,
        Err(e) => return (0.0, Some(format!("spawn: {:#}", e))),
    };
    let mut cdp = match CdpClient::connect(&proc.ws_url).await {
        Ok(c) => c,
        Err(e) => {
            proc.kill();
            return (0.0, Some(format!("connect: {:#}", e)));
        }
    };
    cdp.set_timeouts(Duration::from_secs(20), Duration::from_secs(45));
    let url = server.url("/plain.html");
    let mut navs: Vec<f64> = Vec::new();
    let mut error: Option<String> = None;
    for r in 0..cfg.reps.max(1) {
        match open_page(&mut cdp, &url).await {
            Ok((target, session, nav_ms)) => {
                // Prove the page's own JS runs too (a page that 404s would still
                // reach readyState=complete).
                let plain_expr = helper_call_expr("plainGateRun", "");
                let ok = eval_page(&mut cdp, &session, &plain_expr)
                    .await
                    .map(|(v, _)| v.get("n").and_then(Value::as_f64).unwrap_or(-1.0) == 0.0)
                    .unwrap_or(false);
                let _ = cdp
                    .call("Target.closeTarget", json!({ "targetId": target }), None)
                    .await;
                if !ok {
                    error = Some(format!("rep {}: plain fixture did not answer", r + 1));
                    break;
                }
                navs.push(nav_ms);
            }
            Err(e) => {
                error = Some(format!("rep {}: {:#}", r + 1, e));
                break;
            }
        }
    }
    proc.kill();
    (median_f64(&navs), error)
}

/// Run the whole frame-realm gate.
pub async fn run_frame_gate(
    cfg: FrameGateConfig,
    bin: &str,
    port: u16,
    server: &ProbeServer,
) -> Result<FrameGateReport> {
    let mut arms: Vec<FrameArm> = Vec::new();
    if !cfg.quiet {
        println!(
            "[verify] frame gate: {} × {} iframe(s), {} rep(s), engine {}",
            cfg.iframes, cfg.iframes, cfg.reps, cfg.engine
        );
        if cfg.is_diagnostic() {
            println!(
                "[verify] frame gate: tight: diagnostic, not a gate — per-realm {:.0} ms / total {:.0} ms are reported, never fail the run (WKA90; the default profile is the gate)",
                cfg.per_realm_budget_ms,
                cfg.effective_budget_ms()
            );
        }
    }
    arms.push(run_arm(&cfg, bin, port, server, true).await);
    if cfg.cache_off_arm {
        // One repetition is enough: the number is evidence, not a gate.
        let one = FrameGateConfig {
            reps: 1,
            quiet: cfg.quiet,
            ..cfg.clone()
        };
        arms.push(run_arm(&one, bin, port, server, false).await);
    }
    let (plain_nav_ms, plain_error) = run_plain(&cfg, bin, port, server).await;
    if let Some(e) = &plain_error {
        eprintln!("[verify] frame gate plain page: {}", e);
    }
    Ok(build_frame_report(&cfg, arms, plain_nav_ms, plain_error))
}

// ===========================================================================
// Rendering
// ===========================================================================

/// The `[3] FRAME-REALM GATE` table section.
pub fn render_frame_section(rep: &FrameGateReport) -> String {
    let mut out = String::new();
    if rep.diagnostic {
        out.push_str(
            "\n[3] FRAME-REALM GATE — tight: diagnostic, not a gate (stress profile, WKA90)\n",
        );
        out.push_str(
            "    the two perf budgets below are reported, never fail the run; the DEFAULT profile is the gate\n",
        );
        out.push_str(&format!(
            "    engine {} · {} iframes · {} rep(s) · stress target {:.0} ms total / {:.0} ms per realm\n",
            rep.engine, rep.iframes, rep.reps, rep.budget_ms, rep.per_realm_budget_ms
        ));
    } else {
        out.push_str("\n[3] FRAME-REALM GATE (20-iframe install cost, W759A regression)\n");
        out.push_str(&format!(
            "    engine {} · {} iframes · {} rep(s) · budget {:.0} ms total / {:.0} ms per realm\n",
            rep.engine, rep.iframes, rep.reps, rep.budget_ms, rep.per_realm_budget_ms
        ));
    }
    out.push_str("    arm                  reps total(ms)              per-realm med  append-delta  eval-wall\n");
    for a in &rep.arms {
        if !a.usable() {
            out.push_str(&format!(
                "    {:<20} FAILED {}\n",
                a.label,
                a.error.as_deref().unwrap_or("no repetitions")
            ));
            continue;
        }
        out.push_str(&format!(
            "    {:<20} {:<4} {:<24} {:<14} {:<13} {:.0}\n",
            a.label,
            a.reps.len(),
            a.reps
                .iter()
                .map(|r| format!("{:.0}", r.total_ms))
                .collect::<Vec<_>>()
                .join("/"),
            format!("{:.0} ms", a.median_per_realm_ms),
            format!("{:.0} ms", a.median_delta_ms),
            median_f64(&a.reps.iter().map(|r| r.eval_wall_ms).collect::<Vec<_>>())
        ));
    }
    out.push_str(&format!(
        "    plain page (no frames): nav→ready {:.0} ms (≤{:.0})\n",
        rep.plain_nav_ms, rep.plain_budget_ms
    ));
    if let Some(off) = rep.cache_off_total_ms {
        let on = match rep.primary() {
            Some(a) if a.usable() => format!("{:.0} ms", a.median_total_ms),
            Some(_) => "n/a (cache-ON never completed a repetition)".to_string(),
            None => "n/a (cache-ON arm absent)".to_string(),
        };
        let ratio = match rep.primary() {
            Some(a) if a.usable() && off > 0.0 => {
                format!(" · ratio {:.2}×", a.median_total_ms / off)
            }
            _ => String::new(),
        };
        out.push_str(&format!(
            "    evidence: cache-ON {} vs cache-OFF {:.0} ms{} (install-path attribution; not gated)\n",
            on, off, ratio
        ));
    }
    out.push_str("\n    check                    result  detail\n");
    for c in &rep.checks {
        // In the diagnostic profile the two budget checks are informational.
        let result = if c.pass {
            "PASS"
        } else if rep.diagnostic && (c.name == "frames-budget" || c.name == "per-realm-budget") {
            "DIAG"
        } else {
            "FAIL"
        };
        out.push_str(&format!("    {:<24} {:<7} {}\n", c.name, result, c.detail));
    }
    out
}

/// Machine form of the gate (embedded under `frame_realms` in the verify JSON).
pub fn frame_json(rep: &FrameGateReport) -> Value {
    let arms: Vec<Value> = rep
        .arms
        .iter()
        .map(|a| {
            json!({
                "label": a.label,
                "cache_on": a.cache_on,
                "median_total_ms": a.median_total_ms,
                "median_per_realm_ms": a.median_per_realm_ms,
                "median_delta_ms": a.median_delta_ms,
                "error": a.error,
                "reps": a.reps.iter().map(|r| json!({
                    "n": r.n,
                    "total_ms": r.total_ms,
                    "per_realm_ms": r.per_realm_ms,
                    "eval_wall_ms": r.eval_wall_ms,
                    "median_delta_ms": r.median_delta_ms,
                    "deltas": r.deltas,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    let checks: Vec<Value> = rep
        .checks
        .iter()
        .map(|c| json!({ "name": c.name, "pass": c.pass, "detail": c.detail }))
        .collect();
    let profile = if rep.diagnostic { "diagnostic" } else { "gate" };
    json!({
        "wave": FRAME_WAVE,
        "engine": rep.engine,
        "iframes": rep.iframes,
        "reps": rep.reps,
        "diagnostic": rep.diagnostic,
        "profile": profile,
        "budget_ms": rep.budget_ms,
        "per_realm_budget_ms": rep.per_realm_budget_ms,
        "plain_budget_ms": rep.plain_budget_ms,
        "plain_nav_ms": rep.plain_nav_ms,
        "cache_off_total_ms": rep.cache_off_total_ms,
        "arms": arms,
        "checks": checks,
        "pass": rep.pass(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rep(total: f64, n: usize) -> FrameRep {
        FrameRep {
            n,
            total_ms: total,
            per_realm_ms: if n > 0 { total / n as f64 } else { 0.0 },
            eval_wall_ms: total + 5.0,
            median_delta_ms: total / n.max(1) as f64,
            deltas: vec![total / n.max(1) as f64; n.min(3)],
        }
    }

    fn cfg(iframes: usize) -> FrameGateConfig {
        FrameGateConfig {
            iframes,
            reps: 3,
            cache_off_arm: false,
            ..FrameGateConfig::default()
        }
    }

    fn status(rep: &FrameGateReport, name: &str) -> bool {
        rep.checks
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("missing check {}", name))
            .pass
    }

    #[test]
    fn budget_scales_with_frame_count() {
        assert_eq!(total_budget_for(20, 4500.0), 4500.0);
        // WKA79: the tight total is derived from the tight per-realm budget.
        assert_eq!(
            total_budget_for(REFERENCE_IFRAMES, TIGHT_FRAME_TOTAL_BUDGET_MS),
            5000.0
        );
        assert_eq!(TIGHT_FRAME_TOTAL_BUDGET_MS, 5000.0);
        assert_eq!(DEFAULT_FRAME_TOTAL_BUDGET_MS, 9000.0);
        assert!(TIGHT_FRAME_TOTAL_BUDGET_MS < DEFAULT_FRAME_TOTAL_BUDGET_MS);
        assert!(TIGHT_FRAME_PER_REALM_BUDGET_MS < DEFAULT_FRAME_PER_REALM_BUDGET_MS);
        // The default envelope must still fail the W763A demo's regressed pin
        // (881 ms/realm) and pass its healthy one (256 ms/realm).
        assert!(881.0 > DEFAULT_FRAME_PER_REALM_BUDGET_MS);
        assert!(256.0 < DEFAULT_FRAME_PER_REALM_BUDGET_MS);
        assert!(17626.0 > DEFAULT_FRAME_TOTAL_BUDGET_MS);
        assert!(6028.0 < DEFAULT_FRAME_TOTAL_BUDGET_MS);
        assert_eq!(total_budget_for(10, 4500.0), 2250.0);
        assert_eq!(total_budget_for(0, 4500.0), 225.0);
    }

    /// WKA79: neither shipped total may sit below `per_realm × frames`, and the
    /// default must keep headroom over the 20 × 400 = 8000 ms worst case the
    /// per-realm gate already permits.
    #[test]
    fn budgets_are_derived_from_per_realm_and_cannot_contradict_it() {
        let frames = REFERENCE_IFRAMES;
        let default_floor = total_budget_floor(frames, DEFAULT_FRAME_PER_REALM_BUDGET_MS);
        let tight_floor = total_budget_floor(frames, TIGHT_FRAME_PER_REALM_BUDGET_MS);
        assert_eq!(default_floor, 8000.0);
        assert_eq!(tight_floor, 5000.0);
        assert!(DEFAULT_FRAME_TOTAL_BUDGET_MS >= default_floor);
        assert!(TIGHT_FRAME_TOTAL_BUDGET_MS >= tight_floor);
        // Headroom over the per-realm worst case (the WKA78 metric).
        let default_headroom = (DEFAULT_FRAME_TOTAL_BUDGET_MS / default_floor - 1.0) * 100.0;
        let tight_headroom = (TIGHT_FRAME_TOTAL_BUDGET_MS / tight_floor - 1.0) * 100.0;
        assert!((default_headroom - 12.5).abs() < 1e-9, "{default_headroom}");
        assert!((tight_headroom - 0.0).abs() < 1e-9, "{tight_headroom}");
        // The derivation is a fixed per-run overhead, so a realm-count change
        // moves both budgets by the same factor instead of breaking the floor.
        for n in [1usize, 5, 10, 20, 40, 100] {
            let d = FrameGateConfig {
                iframes: n,
                total_budget_ms: DEFAULT_FRAME_TOTAL_BUDGET_MS,
                per_realm_budget_ms: DEFAULT_FRAME_PER_REALM_BUDGET_MS,
                ..FrameGateConfig::default()
            };
            let t = FrameGateConfig {
                iframes: n,
                total_budget_ms: TIGHT_FRAME_TOTAL_BUDGET_MS,
                per_realm_budget_ms: TIGHT_FRAME_PER_REALM_BUDGET_MS,
                ..FrameGateConfig::default()
            };
            for c in [&d, &t] {
                // Raw scaling of the default keeps overhead proportional, so the
                // floor is never needed for the shipped profiles…
                assert!(c.effective_budget_ms() >= total_budget_floor(n, c.per_realm_budget_ms));
                // …and is monotone in the realm count.
                assert_eq!(
                    c.effective_budget_ms(),
                    c.budget_ms()
                        .max(total_budget_floor(n, c.per_realm_budget_ms))
                );
            }
        }
    }

    /// WKA90: the tight profile is a **diagnostic**, so it passes both a healthy
    /// quiet host (WKA78's 217–237 ms/realm, 4388–4567 ms) and a load-inflated
    /// host (WKA90's 367 ms/realm at load 8) without ever failing the run — while
    /// still *recording* the measured number. The WKA79 total floor stays visible.
    #[test]
    fn wka90_diagnostic_tight_never_gates_even_when_over_target() {
        let quiet = summarize_arm(
            "quickjs·cache-on".into(),
            true,
            vec![rep(4388.0, 20), rep(4567.0, 20), rep(4740.0, 20)],
            None,
        );
        // 367 ms/realm, 7348 ms total — a healthy pin measured at load 8 (WKA90).
        let loaded = summarize_arm(
            "quickjs·cache-on".into(),
            true,
            vec![rep(7348.0, 20), rep(7340.0, 20), rep(7360.0, 20)],
            None,
        );
        let tight = FrameGateConfig {
            iframes: 20,
            total_budget_ms: TIGHT_FRAME_TOTAL_BUDGET_MS,
            per_realm_budget_ms: TIGHT_FRAME_PER_REALM_BUDGET_MS,
            ..FrameGateConfig::default()
        };
        assert!(tight.is_diagnostic());
        assert_eq!(tight.effective_budget_ms(), 5000.0);
        // Healthy quiet host: PASS.
        let r = build_frame_report(&tight, vec![quiet], 18.0, None);
        assert!(r.pass(), "quiet tight failed: {:?}", r.failures());
        assert!(r.diagnostic);
        assert_eq!(r.budget_ms, 5000.0);
        // Load-inflated host (7348 ms > 5000): STILL passes — a diagnostic cannot
        // fail on a load-sensitive budget…
        let r = build_frame_report(&tight, vec![loaded], 18.0, None);
        assert!(r.pass(), "loaded tight must not fail: {:?}", r.failures());
        assert!(status(&r, "frames-budget"));
        assert!(status(&r, "per-realm-budget"));
        // …but the measured number and "OVER"/"NOT gated" are still reported.
        let per = r
            .checks
            .iter()
            .find(|c| c.name == "per-realm-budget")
            .unwrap();
        assert!(per.detail.contains("367"), "number lost: {}", per.detail);
        assert!(
            per.detail.contains("OVER") && per.detail.contains("NOT gated"),
            "diagnostic wording missing: {}",
            per.detail
        );

        // WKA78's legacy command line still floors 4500 → 5000 (visible).
        let legacy = FrameGateConfig {
            total_budget_ms: 4500.0,
            ..tight.clone()
        };
        assert_eq!(legacy.budget_ms(), 4500.0, "raw scaling stays observable");
        assert_eq!(
            legacy.effective_budget_ms(),
            5000.0,
            "floor to per_realm×frames"
        );
        let arm = summarize_arm("quickjs·cache-on".into(), true, vec![rep(4388.0, 20)], None);
        let r = build_frame_report(&legacy, vec![arm], 18.0, None);
        assert!(r
            .checks
            .iter()
            .any(|c| c.name == "frames-budget" && c.detail.contains("floored from 4500")));
    }

    /// WKA90: the **default gate** must still fail the WKA58 1081–1383 ms/realm
    /// regression loudly. The tight profile is now a diagnostic, so it reports
    /// the same huge number without failing — the guarantee lives in the default.
    #[test]
    fn wka90_default_gate_still_fails_the_real_frame_regression() {
        // 1081 / 1200 / 1383 ms per realm × 20 realms.
        let arm = summarize_arm(
            "quickjs·cache-on".into(),
            true,
            vec![rep(21620.0, 20), rep(24000.0, 20), rep(27660.0, 20)],
            None,
        );
        // DEFAULT = the gate.
        let gate = FrameGateConfig {
            iframes: 20,
            total_budget_ms: DEFAULT_FRAME_TOTAL_BUDGET_MS,
            per_realm_budget_ms: DEFAULT_FRAME_PER_REALM_BUDGET_MS,
            ..FrameGateConfig::default()
        };
        assert!(!gate.is_diagnostic(), "the default profile is the gate");
        let r = build_frame_report(&gate, vec![arm.clone()], 18.0, None);
        assert!(!r.pass(), "default must fail the regression");
        assert!(!status(&r, "frames-budget"));
        assert!(!status(&r, "per-realm-budget"));
        assert!(r.failures().iter().any(|f| f.contains("frames-budget")));
        // Margin: median total ≥ 2.4× budget, per-realm (1200) ≥ 3× 400.
        assert!(
            arm.median_total_ms / gate.effective_budget_ms() >= 2.4,
            "{} vs {}",
            arm.median_total_ms,
            gate.effective_budget_ms()
        );
        assert!(arm.median_per_realm_ms / DEFAULT_FRAME_PER_REALM_BUDGET_MS >= 3.0);

        // W759A's ≈690 ms/realm (13222–13351 ms) also fails the default gate.
        let arm690 = summarize_arm(
            "quickjs·cache-on".into(),
            true,
            vec![rep(13222.0, 20), rep(13263.0, 20), rep(13351.0, 20)],
            None,
        );
        let r = build_frame_report(&gate, vec![arm690], 18.0, None);
        assert!(!status(&r, "frames-budget") && !status(&r, "per-realm-budget"));

        // The tight DIAGNOSTIC records the same regression but does not fail.
        let tight = FrameGateConfig {
            total_budget_ms: TIGHT_FRAME_TOTAL_BUDGET_MS,
            per_realm_budget_ms: TIGHT_FRAME_PER_REALM_BUDGET_MS,
            ..FrameGateConfig::default()
        };
        assert!(tight.is_diagnostic());
        let r = build_frame_report(&tight, vec![arm], 18.0, None);
        assert!(r.pass(), "diagnostic must not fail: {:?}", r.failures());
        let per = r
            .checks
            .iter()
            .find(|c| c.name == "per-realm-budget")
            .unwrap();
        assert!(
            per.detail.contains("1200") && per.detail.contains("NOT gated"),
            "the regression number must still be reported: {}",
            per.detail
        );
    }

    /// WKA90: only the stress profile (per-realm ≤ 250) is demoted; a deliberate
    /// stricter-than-default gate (e.g. 300) still gates, and 400 is the default.
    #[test]
    fn wka90_only_the_stress_profile_is_diagnostic() {
        let mk = |per: f64| FrameGateConfig {
            per_realm_budget_ms: per,
            ..FrameGateConfig::default()
        };
        assert!(mk(TIGHT_FRAME_PER_REALM_BUDGET_MS).is_diagnostic());
        assert!(mk(200.0).is_diagnostic(), "anything ≤ tight is stress");
        assert!(
            !mk(DEFAULT_FRAME_PER_REALM_BUDGET_MS).is_diagnostic(),
            "the default gates"
        );
        assert!(
            !mk(300.0).is_diagnostic(),
            "a deliberate 300 gate still gates"
        );
        // A gating 300 on the regression still fails.
        let arm = summarize_arm(
            "quickjs·cache-on".into(),
            true,
            vec![rep(24000.0, 20)],
            None,
        );
        let c = FrameGateConfig {
            total_budget_ms: 300.0 * 20.0,
            per_realm_budget_ms: 300.0,
            ..FrameGateConfig::default()
        };
        let r = build_frame_report(&c, vec![arm], 18.0, None);
        assert!(!r.pass());
    }

    /// WKA90: the WKA79 structural rule still holds for the diagnostic profile —
    /// its recorded total can never be stricter than per_realm × frames.
    #[test]
    fn wka90_diagnostic_keeps_the_wka79_floor() {
        let c = FrameGateConfig {
            iframes: 20,
            total_budget_ms: 4500.0,
            per_realm_budget_ms: TIGHT_FRAME_PER_REALM_BUDGET_MS,
            ..FrameGateConfig::default()
        };
        assert!(c.is_diagnostic());
        assert_eq!(
            c.effective_budget_ms(),
            total_budget_floor(20, TIGHT_FRAME_PER_REALM_BUDGET_MS)
        );
        assert_eq!(c.effective_budget_ms(), 5000.0);
    }

    #[test]
    fn w759a_pre_regression_cost_passes() {
        // before eb47e688: 3837 / 4035 / 4281 ms for 20 frames.
        let arm = summarize_arm(
            "quickjs·cache-on".into(),
            true,
            vec![rep(3837.0, 20), rep(4035.0, 20), rep(4281.0, 20)],
            None,
        );
        let r = build_frame_report(&cfg(20), vec![arm], 40.0, None);
        assert!(r.pass(), "failed: {:?}", r.failures());
        assert!(r.primary().unwrap().median_per_realm_ms < 250.0);
    }

    #[test]
    fn w759a_post_regression_cost_fails_both_frame_checks() {
        // after a2f497c5: 13222 / 13263 / 13351 ms for 20 frames ⇒ 690 ms/frame.
        let arm = summarize_arm(
            "quickjs·cache-on".into(),
            true,
            vec![rep(13222.0, 20), rep(13263.0, 20), rep(13351.0, 20)],
            None,
        );
        let r = build_frame_report(&cfg(20), vec![arm], 40.0, None);
        assert!(!r.pass());
        assert!(!status(&r, "frames-budget"));
        assert!(!status(&r, "per-realm-budget"));
        assert!(r.failures().iter().any(|f| f.contains("frames-budget")));
    }

    #[test]
    fn one_slow_rep_does_not_fail_a_median_based_gate() {
        // Median of 3837/4035/13351 is 4035 ⇒ pass (a single stall is noise).
        let arm = summarize_arm(
            "quickjs·cache-on".into(),
            true,
            vec![rep(3837.0, 20), rep(4035.0, 20), rep(13351.0, 20)],
            None,
        );
        let r = build_frame_report(&cfg(20), vec![arm], 40.0, None);
        assert!(status(&r, "frames-budget"));
    }

    #[test]
    fn plain_page_budget_is_separate() {
        let arm = summarize_arm("quickjs·cache-on".into(), true, vec![rep(4000.0, 20)], None);
        let ok = build_frame_report(&cfg(20), vec![arm.clone()], 60.0, None);
        assert!(status(&ok, "plain-page"));
        let slow = build_frame_report(&cfg(20), vec![arm], 5000.0, None);
        assert!(!status(&slow, "plain-page"));
        let err = build_frame_report(&cfg(20), vec![], 0.0, Some("spawn: port busy".into()));
        assert!(!status(&err, "plain-page"));
    }

    #[test]
    fn incomplete_arm_fails_the_gate() {
        let arm = summarize_arm(
            "quickjs·cache-on".into(),
            true,
            vec![rep(4000.0, 10)],
            Some("rep 2: page created 10 of 20 frames".into()),
        );
        let r = build_frame_report(&cfg(20), vec![arm], 40.0, None);
        assert!(!r.pass());
        assert!(!status(&r, "arm-completed"));
    }

    #[test]
    fn smoke_profile_halves_the_budget() {
        let s = FrameGateConfig::smoke();
        assert_eq!(s.iframes, 10);
        assert_eq!(s.budget_ms(), DEFAULT_FRAME_TOTAL_BUDGET_MS / 2.0);
        assert_eq!(s.budget_ms(), 4500.0);
        assert!(!s.cache_off_arm);
    }

    #[test]
    fn parse_frame_rep_reads_the_fixture_payload() {
        let v =
            json!({ "n": 20, "total": 4000.0, "perRealm": 200.0, "deltas": [180.0, 220.0, 200.0] });
        let r = parse_frame_rep(&v, 4100.0);
        assert_eq!(r.n, 20);
        assert_eq!(r.total_ms, 4000.0);
        assert_eq!(r.per_realm_ms, 200.0);
        assert_eq!(r.median_delta_ms, 200.0);
        assert_eq!(r.eval_wall_ms, 4100.0);
        // A payload without perRealm falls back to total/n.
        let v2 = json!({ "n": 4, "total": 800.0, "deltas": [] });
        assert_eq!(parse_frame_rep(&v2, 0.0).per_realm_ms, 200.0);
    }

    #[test]
    fn cache_off_arm_is_evidence_not_a_gate() {
        let on = summarize_arm(
            "quickjs·cache-on".into(),
            true,
            vec![rep(13222.0, 20)],
            None,
        );
        let off = summarize_arm(
            "quickjs·cache-off".into(),
            false,
            vec![rep(4184.0, 20)],
            None,
        );
        let r = build_frame_report(&cfg(20), vec![on, off], 40.0, None);
        assert_eq!(r.cache_off_total_ms, Some(4184.0));
        // The gate fails on the cache-ON arm only; cache-off never changes the verdict.
        assert!(!status(&r, "frames-budget"));
        let on = summarize_arm("quickjs·cache-on".into(), true, vec![rep(4000.0, 20)], None);
        let off = summarize_arm(
            "quickjs·cache-off".into(),
            false,
            vec![rep(9000.0, 20)],
            None,
        );
        let r = build_frame_report(&cfg(20), vec![on, off], 40.0, None);
        assert!(r.pass(), "failed: {:?}", r.failures());
    }
}
