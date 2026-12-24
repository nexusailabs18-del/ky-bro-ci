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
//! **≤9000 ms**, per realm **≤400 ms**, plain page **≤2000 ms**; the tight
//! variants (`--frame-budget-ms 4500 --frame-per-realm-ms 250`) target a quiet
//! host. Measured envelopes are in the [`DEFAULT_FRAME_TOTAL_BUDGET_MS`] doc:
//! the healthy pin is 222–256 ms/realm (4.9–6.0 s), the regressed pin 856–881
//! ms/realm (15.1–17.9 s), so both frame checks fail the regression by ≈2×. A `KYVELIX_PRELUDE_CACHE=0` arm is measured in
//! the full profile as *evidence* (it separates "install path" from "page JS")
//! and is reported, not gated.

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

/// 20-iframe page budget (ms).
///
/// Calibrated by the W763A demo on a loaded host (load ≈2), bins only:
///
/// | pin | cache-ON total | per realm |
/// |---|---|---|
/// | before `eb47e688` (healthy) | 4899 / 5120 / 6028 ms | 222–256 ms |
/// | newest available `af97bcf7` | **15114 / 17626 / 17882 ms** | **856–881 ms** |
///
/// A 4500 ms budget (the number W763A was scoped with) would fail the *healthy*
/// pin at 6028 ms on a busy machine, so the default sits at 9000 ms: 1.5× above
/// the healthy envelope and 1.7× below the regression. Use
/// `--frame-budget-ms 4500` / `--frame-per-realm-ms 250` on a quiet host, where
/// W759A measured 3837–4628 ms and ≈202 ms/realm.
pub const DEFAULT_FRAME_TOTAL_BUDGET_MS: f64 = 9000.0;

/// The tight variant (`--frame-budget-ms 4500`): the W763A task's suggested
/// number, valid on a quiet host where the before-pin cost is ≈3.8–4.3 s.
pub const TIGHT_FRAME_TOTAL_BUDGET_MS: f64 = 4500.0;
/// Per-frame-realm budget (ms). W763A measured 222–256 ms on the healthy pin
/// and 856–881 ms on the regressed one; 400 ms is the discriminator (W759A saw
/// ≈202 vs ≈690 on its host).
pub const DEFAULT_FRAME_PER_REALM_BUDGET_MS: f64 = 400.0;
/// The tight per-realm variant for a quiet host.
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

    /// The gating total budget for the configured frame count (linear in the
    /// frame count, quoted at [`REFERENCE_IFRAMES`]).
    pub fn budget_ms(&self) -> f64 {
        total_budget_for(self.iframes, self.total_budget_ms)
    }
}

/// Scale the 20-iframe budget to `iframes`.
pub fn total_budget_for(iframes: usize, total_budget_ms: f64) -> f64 {
    let n = iframes.max(1) as f64;
    total_budget_ms * n / REFERENCE_IFRAMES as f64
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
    pub checks: Vec<Check>,
}

impl FrameGateReport {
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
    let budget = cfg.budget_ms();
    let primary = arms.iter().find(|a| a.cache_on).cloned();
    let all_ok = !arms.is_empty() && arms.iter().all(|a| a.usable());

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
        Some(a) if a.usable() => (
            a.median_total_ms <= budget,
            format!(
                "{}·{} iframes med {:.0} ms (≤{:.0}) · reps {}",
                cfg.engine,
                cfg.iframes,
                a.median_total_ms,
                budget,
                a.reps
                    .iter()
                    .map(|r| format!("{:.0}", r.total_ms))
                    .collect::<Vec<_>>()
                    .join("/")
            ),
        ),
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
        Some(a) if a.usable() => (
            a.median_per_realm_ms <= cfg.per_realm_budget_ms,
            format!(
                "per realm med {:.0} ms (≤{:.0}) · append-delta med {:.0} ms · eval wall med {:.0} ms",
                a.median_per_realm_ms,
                cfg.per_realm_budget_ms,
                a.median_delta_ms,
                median_f64(&a.reps.iter().map(|r| r.eval_wall_ms).collect::<Vec<_>>())
            ),
        ),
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
    out.push_str("\n[3] FRAME-REALM GATE (20-iframe install cost, W759A regression)\n");
    out.push_str(&format!(
        "    engine {} · {} iframes · {} rep(s) · budget {:.0} ms total / {:.0} ms per realm\n",
        rep.engine, rep.iframes, rep.reps, rep.budget_ms, rep.per_realm_budget_ms
    ));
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
        out.push_str(&format!(
            "    {:<24} {:<7} {}\n",
            c.name,
            if c.pass { "PASS" } else { "FAIL" },
            c.detail
        ));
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
    json!({
        "wave": FRAME_WAVE,
        "engine": rep.engine,
        "iframes": rep.iframes,
        "reps": rep.reps,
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
        assert_eq!(
            total_budget_for(REFERENCE_IFRAMES, TIGHT_FRAME_TOTAL_BUDGET_MS),
            4500.0
        );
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
