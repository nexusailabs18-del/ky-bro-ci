//! KYVELIX-W753A: **one-command release verification** (`kyvelix-gate-runner
//! verify`).
//!
//! A reviewer has the release **bins only** — no workspace, no `cargo`, no
//! Node scripts, no test corpus. This module reproduces the published release
//! claims from exactly those bins:
//!
//! 1. **startup** — `spawn → /json/version` (cold-start claim, §12 ≤150 ms).
//! 2. **auto engine selection** — the heavy-JS hint (W728A) must keep QuickJS
//!    for light pages (`example.com`, `news.ycombinator.com`,
//!    `wikipedia.org`) and pick JSC for JS-heavy ones (`usa.gov`, `react.dev`,
//!    `aliexpress`, `bbc`), while `--js-backend` still overrides both ways.
//! 3. **TTE** — time-to-correct-extraction med/p95 per site, block-aware
//!    (challenge / captcha / consent pages are detected and excluded).
//! 4. **sequential retention** — N `create → navigate → ready → extract →
//!    close` cycles in ONE process, per-100-cycle RSS deltas, tail slope and a
//!    plateau / bounded / slope verdict.
//! 5. **100-tab soak** — marginal MB per tab and the ≤2048 MB budget.
//! 6. **fingerprint gate** (W763A) — the canvas/WebGL/realm/leak contract the
//!    W752A/W757A regressions slipped past: canvas hash stable across the whole
//!    GL init sequence, top == iframe, world-2 identical, QJS == JSC,
//!    per-persona distinct, no `__ky*` globals, `document.all` trio,
//!    `[object Performance]`, `timeOrigin` sanity, Worker round trip and the UA
//!    stylesheet margin. Engine-only — no Chrome, no Node, no corpus.
//! 7. **frame-realm perf gate** (W763A) — a 20-iframe fixture and a plain
//!    control page, so the W759A-class "690 ms per frame realm" regression
//!    fails CI instead of shipping. See [`crate::verify_frame`].
//!
//! ## The `readyTimeouts` semantics fix (W740A caveat)
//!
//! The W740A harness field `readyTimeouts` equalled the cycle count in every
//! run because it counted `Kyvelix.ready` replies with `ready:false`. That
//! reply is **documented behaviour**, not a failure: `Kyvelix.ready` is the
//! native readiness probe and for a script-bearing page it answers
//! `ready:false, found:…` immediately (the page's hydration continues; the
//! call still serves as the nav-idle barrier). Counting it as a timeout made a
//! healthy 400-cycle run report `readyTimeouts=400`.
//!
//! [`CycleCounters`] therefore separates:
//!
//! * `ready_polls` — `Kyvelix.ready` round trips attempted (normally one per
//!   cycle; it answers "was the barrier used?", never "did it fail?");
//! * `ready_timeout` — the barrier never answered inside its budget (a true
//!   transport/timeout failure);
//! * `nav_failures` — `Page.navigate` returned `errorText` or failed;
//! * `extract_failures` — `Kyvelix.extract` failed / answered `ok:false`;
//! * `extract_empty` — extraction answered but the extracted text was empty
//!   (an empty page, a blocked page, or a hydration-only page — reported, not
//!   conflated with a failure);
//! * `create_failures` / `close_failures` — target lifecycle failures.
//!
//! Every median / p95 computed from [`TteRun`]s **excludes timed-out runs
//! explicitly** ([`TteStats::n_excluded_timeout`]) and blocked runs
//! ([`TteStats::n_excluded_blocked`]); a site whose every run timed out is
//! reported `censored` with `med_ms: None` instead of a fake number.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::async_ready::{wait_for_ready_cached, ReadinessContract};
use crate::harness::{
    classify_engine_stack, data_corpus, median_f64, percentile_f64, read_rss_sample, CdpClient,
    EngineProcess, StderrMode, ENGINE_PROBE_EXPR,
};
use crate::scrape::{classify_page, probe_page_facts_detailed, PageFacts};
use crate::verify_frame::{
    frame_json, render_frame_section, FrameGateConfig, FrameGateReport, DEFAULT_FRAME_ENGINE,
    DEFAULT_FRAME_IFRAMES, DEFAULT_FRAME_PER_REALM_BUDGET_MS, DEFAULT_FRAME_REPS,
    DEFAULT_FRAME_TOTAL_BUDGET_MS, DEFAULT_PLAIN_BUDGET_MS, SMOKE_FRAME_IFRAMES,
    SMOKE_FRAME_REPS,
};
use crate::verify_fp::{
    fp_json, render_fp_section, FpGateConfig, FpGateReport, DEFAULT_FP_ENGINES,
    DEFAULT_FP_PERSONAS, DEFAULT_FP_WORLDS, SMOKE_FP_PERSONAS,
};
use crate::verify_probe::ProbeServer;

/// Wave tag written into the JSON.
pub const VERIFY_WAVE: &str = "W753A";

/// Default CDP port for every verify arm (distinct from soak 9555, scrape
/// 9577, WPT 9433/9443 and the gate-runner 9333 so concurrent runs cannot
/// collide).
pub const DEFAULT_VERIFY_CDP_PORT: u16 = 10_780;

/// Per-site extraction (TTE) budget; the site is marked `timed_out`
/// (censored) when the predicate never becomes true inside it.
pub const DEFAULT_SITE_TIMEOUT_MS: u64 = 30_000;

/// Retention cycles for the `full` profile.
pub const DEFAULT_RETENTION_CYCLES: usize = 200;
/// TTE repetitions per site for the `full` profile (median/p95 source).
pub const DEFAULT_TTE_RUNS: usize = 3;
/// Tabs for the soak arm of the `full` profile.
pub const DEFAULT_SOAK_TABS: usize = 100;
/// Startup repetitions.
pub const DEFAULT_STARTUP_RUNS: usize = 5;

// ===========================================================================
// Sites + expected engine (auto-selection assertions)
// ===========================================================================

/// The engine the heavy-JS auto-selection must land on for a site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineExpect {
    /// Extraction mode default: lean QuickJS (light/static pages).
    QuickJs,
    /// Heavy-JS override (W728A): JSC for script-weighty SPA/SSR documents.
    Jsc,
}

impl EngineExpect {
    pub fn as_str(self) -> &'static str {
        match self {
            EngineExpect::QuickJs => "quickjs",
            EngineExpect::Jsc => "jsc",
        }
    }
    /// Does an observed engine class satisfy the expectation?
    pub fn matches(self, engine: &str) -> bool {
        engine == self.as_str()
    }
}

/// Where the TTE predicate is allowed to find the marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SitePredicate {
    /// Static page: the delivered document is the extraction result, so the
    /// `<title>` counts. This also makes the marker locale-proof: a persona's
    /// `Accept-Language` can localise the body text of `example.com`, but the
    /// title stays "Example Domain".
    TitleOrText,
    /// JS-heavy page: the claim is that **hydration** produces visible text,
    /// so only the rendered body text counts (a `<title>` present at parse
    /// time would fake a fast TTE).
    TextOnly,
}

impl SitePredicate {
    pub fn include_title(self) -> bool {
        matches!(self, SitePredicate::TitleOrText)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            SitePredicate::TitleOrText => "title-or-text",
            SitePredicate::TextOnly => "text-only",
        }
    }
}

/// One site in the auto-selection + TTE matrix.
#[derive(Debug, Clone, Copy)]
pub struct AutoSite {
    pub name: &'static str,
    pub url: &'static str,
    /// Marker the extraction predicate waits for.
    pub marker: &'static str,
    pub expect: EngineExpect,
    pub predicate: SitePredicate,
}

/// The W753A matrix: light pages stay QuickJS, heavy pages switch to JSC.
pub const AUTO_SITES: &[AutoSite] = &[
    AutoSite {
        name: "example.com",
        url: "https://example.com/",
        marker: "Example Domain",
        expect: EngineExpect::QuickJs,
        predicate: SitePredicate::TitleOrText,
    },
    AutoSite {
        name: "news.ycombinator.com",
        url: "https://news.ycombinator.com/",
        marker: "Hacker News",
        expect: EngineExpect::QuickJs,
        predicate: SitePredicate::TitleOrText,
    },
    AutoSite {
        name: "wikipedia.org",
        url: "https://www.wikipedia.org/",
        marker: "Wikipedia",
        expect: EngineExpect::QuickJs,
        predicate: SitePredicate::TitleOrText,
    },
    AutoSite {
        name: "usa.gov",
        url: "https://www.usa.gov/",
        marker: "USAGov",
        expect: EngineExpect::Jsc,
        predicate: SitePredicate::TextOnly,
    },
    AutoSite {
        name: "react.dev",
        url: "https://react.dev/",
        marker: "The library for web and native user interfaces",
        expect: EngineExpect::Jsc,
        predicate: SitePredicate::TextOnly,
    },
    AutoSite {
        name: "aliexpress",
        url: "https://www.aliexpress.com/",
        marker: "AliExpress",
        expect: EngineExpect::Jsc,
        predicate: SitePredicate::TextOnly,
    },
    AutoSite {
        name: "bbc",
        url: "https://www.bbc.com/",
        marker: "BBC",
        expect: EngineExpect::Jsc,
        predicate: SitePredicate::TextOnly,
    },
];

/// Look up a matrix site by name or URL fragment (CLI `--sites`).
pub fn auto_site(query: &str) -> Option<AutoSite> {
    let q = query.trim().trim_end_matches('/').to_ascii_lowercase();
    AUTO_SITES.iter().copied().find(|s| {
        s.name == q
            || s.name.trim_end_matches('/') == q
            || s.url.to_ascii_lowercase().contains(q.as_str())
    })
}

/// The site targeted by the retention arm (published plateau claim).
pub const RETENTION_SITE: &str = "news.ycombinator.com";

// ===========================================================================
// Cycle counters — the readyTimeouts semantics fix
// ===========================================================================

/// What one `Kyvelix.ready` call did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadyObservation {
    /// The barrier answered `ready:true`.
    Ready,
    /// The barrier answered `ready:false` — DOCUMENTED behaviour for
    /// script-bearing pages (hydration continues); NOT a failure.
    AnsweredNotReady,
    /// The barrier never answered inside its budget (transport/timeout).
    Timeout,
}

/// Per-arm cycle health counters. See the module docs for why
/// `ready=false` is not counted as a timeout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CycleCounters {
    pub cycles: u64,
    /// `Kyvelix.ready` round trips attempted (increments on every observation,
    /// including the not-ready answer).
    pub ready_polls: u64,
    /// The ready barrier never answered inside its budget — a TRUE failure.
    pub ready_timeout: u64,
    pub nav_failures: u64,
    pub extract_failures: u64,
    /// Extraction answered but the text was empty.
    pub extract_empty: u64,
    pub create_failures: u64,
    pub close_failures: u64,
}

impl CycleCounters {
    /// One cycle started.
    pub fn begin_cycle(&mut self) {
        self.cycles += 1;
    }

    /// Record one ready-barrier observation.
    pub fn observe_ready(&mut self, obs: ReadyObservation) {
        self.ready_polls += 1;
        if obs == ReadyObservation::Timeout {
            self.ready_timeout += 1;
        }
    }

    /// Record one extraction: `Err(())` = the command failed, `Ok(text)` =
    /// answered (empty text is counted separately, never as a failure).
    pub fn observe_extract(&mut self, outcome: Result<Option<&str>, ()>) {
        match outcome {
            Err(()) => self.extract_failures += 1,
            Ok(Some(text)) => {
                if text.trim().is_empty() {
                    self.extract_empty += 1;
                }
            }
            Ok(None) => self.extract_empty += 1,
        }
    }

    /// Did every cycle run without a lifecycle/barrier failure? (Empty
    /// extraction is reported but does not fail health — a hydrated-only site
    /// legitimately extracts empty text.)
    pub fn healthy(&self) -> bool {
        self.ready_timeout == 0
            && self.nav_failures == 0
            && self.extract_failures == 0
            && self.create_failures == 0
            && self.close_failures == 0
            && self.cycles > 0
    }

    pub fn to_json(&self) -> Value {
        json!({
            "cycles": self.cycles,
            "ready_polls": self.ready_polls,
            "ready_timeout": self.ready_timeout,
            "nav_failures": self.nav_failures,
            "extract_failures": self.extract_failures,
            "extract_empty": self.extract_empty,
            "create_failures": self.create_failures,
            "close_failures": self.close_failures,
            "healthy": self.healthy(),
        })
    }
}

// ===========================================================================
// Retention math (pure)
// ===========================================================================

/// Per-block (default per-100-cycle) RSS deltas in MB. The first block is
/// measured against `baseline_kb`; a shrunken final block is normalised? NO —
/// it is reported as-is together with its block size, so "last-100 delta"
/// stays comparable across arms of the same length.
pub fn per_block_deltas_mb(rss_kb: &[u64], baseline_kb: u64, block: usize) -> Vec<f64> {
    if block == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut prev = baseline_kb;
    let mut i = 0;
    while i < rss_kb.len() {
        let end = (i + block).min(rss_kb.len());
        let last = rss_kb[end - 1];
        out.push((last as f64 - prev as f64) / 1024.0);
        prev = last;
        i = end;
    }
    out
}

/// Least-squares slope in MB per cycle over a series of RSS samples (KiB).
pub fn slope_mb_per_cycle(rss_kb: &[u64]) -> f64 {
    let n = rss_kb.len();
    if n < 2 {
        return 0.0;
    }
    let nf = n as f64;
    let mean_x = (nf - 1.0) / 2.0;
    let mean_y: f64 = rss_kb.iter().map(|v| *v as f64).sum::<f64>() / nf;
    let mut num = 0.0;
    let mut den = 0.0;
    for (i, v) in rss_kb.iter().enumerate() {
        let dx = i as f64 - mean_x;
        num += dx * (*v as f64 - mean_y);
        den += dx * dx;
    }
    if den == 0.0 {
        return 0.0;
    }
    // KiB → MB
    num / den / 1024.0
}

/// Thresholds that turn a series into a verdict.
#[derive(Debug, Clone, Copy)]
pub struct RetentionThresholds {
    /// Cycle index where warm-up ends (the pool/worker/first-world cost lands
    /// in the first ~6 cycles, so the published method starts its baseline
    /// window at cycle 20).
    pub warmup_cycles: usize,
    /// Tail window for the slope (cycles).
    pub tail_cycles: usize,
}

impl Default for RetentionThresholds {
    fn default() -> Self {
        Self {
            warmup_cycles: 20,
            tail_cycles: 50,
        }
    }
}

/// `Plateau` = flat tail; `Bounded` = a floor plus slow creep (JSC's
/// allocator profile); `Slope` = leaks with the cycle count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionClass {
    Plateau,
    Bounded,
    Slope,
}

impl RetentionClass {
    pub fn as_str(self) -> &'static str {
        match self {
            RetentionClass::Plateau => "PLATEAU",
            RetentionClass::Bounded => "BOUNDED",
            RetentionClass::Slope => "SLOPE",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RetentionVerdict {
    pub class: RetentionClass,
    pub tail_slope_mb: f64,
    pub all_slope_mb: f64,
    pub last_block_delta_mb: Option<f64>,
    pub first_block_delta_mb: Option<f64>,
    pub ceiling_mb: f64,
    /// `true` when the arm is acceptable (plateau for every arm; a bounded
    /// arm is acceptable only when the caller asked for one).
    pub pass: bool,
    pub reasons: Vec<String>,
}

/// Classify a retention series.
///
/// * tail slope ≤ 0.05 MB/cyc **and** the last 100-cycle delta ≤ 8 MB →
///   `Plateau` (W740A QJS: tail-50 0.009–0.015, last block +1.2…+2.2 MB);
/// * otherwise tail slope ≤ 0.50 MB/cyc **and** last block ≤ 60 MB →
///   `Bounded` (W740A JSC: 0.3–0.45 MB/cyc inside a 620–750 MB band);
/// * otherwise `Slope`.
pub fn evaluate_retention(
    rss_kb: &[u64],
    baseline_kb: u64,
    thresholds: &RetentionThresholds,
    require_plateau: bool,
) -> RetentionVerdict {
    let all_slope = slope_mb_per_cycle(rss_kb);
    let skip = thresholds.warmup_cycles.min(rss_kb.len());
    let tail_start = rss_kb.len().saturating_sub(thresholds.tail_cycles).max(skip);
    let tail_slope = if rss_kb.len() > tail_start + 1 {
        slope_mb_per_cycle(&rss_kb[tail_start..])
    } else {
        0.0
    };
    let blocks = per_block_deltas_mb(rss_kb, baseline_kb, 100);
    let first_block = blocks.first().copied();
    let last_block = blocks.last().copied();
    let ceiling_mb = rss_kb.iter().copied().max().unwrap_or(0) as f64 / 1024.0;

    let last_ok = last_block.map(|d| d <= 8.0).unwrap_or(true);
    let last_bounded = last_block.map(|d| d <= 60.0).unwrap_or(true);
    let class = if tail_slope <= 0.05 && last_ok {
        RetentionClass::Plateau
    } else if tail_slope <= 0.50 && last_bounded {
        RetentionClass::Bounded
    } else {
        RetentionClass::Slope
    };

    let mut reasons = Vec::new();
    let pass = match class {
        RetentionClass::Plateau => true,
        RetentionClass::Bounded if !require_plateau => true,
        RetentionClass::Bounded => {
            reasons.push(format!(
                "bounded (tail {:.3} MB/cyc, last-100 {:+.1} MB) but the arm requires a plateau",
                tail_slope,
                last_block.unwrap_or(0.0)
            ));
            false
        }
        RetentionClass::Slope => {
            reasons.push(format!(
                "linear growth: tail {:.3} MB/cyc > 0.50, last-100 {:+.1} MB",
                tail_slope,
                last_block.unwrap_or(0.0)
            ));
            false
        }
    };
    if rss_kb.len() < thresholds.warmup_cycles + 10 {
        reasons.push(format!(
            "{} cycles is shorter than the {} warm-up + 10-cycle minimum; the asymptote is not observable",
            rss_kb.len(),
            thresholds.warmup_cycles
        ));
    }
    RetentionVerdict {
        class,
        tail_slope_mb: tail_slope,
        all_slope_mb: all_slope,
        last_block_delta_mb: last_block,
        first_block_delta_mb: first_block,
        ceiling_mb,
        pass,
        reasons,
    }
}

// ===========================================================================
// TTE statistics (pure) — timed-out runs excluded explicitly
// ===========================================================================

/// One TTE observation.
#[derive(Debug, Clone)]
pub struct TteRun {
    pub site: String,
    pub url: String,
    /// CDP target id (correlates the run with the engine log decision line).
    pub target: String,
    /// Engine that actually served the page (`quickjs` / `jsc` / `unknown`).
    pub engine: String,
    /// Selector decision parsed from the engine log ("" when unavailable).
    pub decision: String,
    /// Milliseconds nav-send → extraction predicate true (or the cap).
    pub tte_ms: f64,
    /// Censored: the predicate never became true inside the budget.
    pub timed_out: bool,
    /// Block / challenge / captcha / consent page (excluded from statistics).
    pub blocked: bool,
    pub block_reason: Option<String>,
    pub text_len: Option<usize>,
    pub polls: u32,
    pub nav_failure: bool,
}

impl TteRun {
    /// Is this observation usable for med/p95?
    pub fn includable(&self) -> bool {
        !self.timed_out && !self.blocked && !self.nav_failure
    }
}

/// Aggregated TTE for one site.
#[derive(Debug, Clone)]
pub struct TteStats {
    pub site: String,
    pub engine: String,
    pub runs: usize,
    pub n_in: usize,
    pub n_excluded_timeout: usize,
    pub n_excluded_blocked: usize,
    pub n_excluded_nav: usize,
    pub med_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    /// Every run timed out (or there were none): no med/p95 is claimed.
    pub censored: bool,
}

/// Aggregate one site's runs; timed-out and blocked runs are excluded from
/// med/p95 and counted in their own fields.
pub fn tte_stats(site: &str, runs: &[TteRun]) -> TteStats {
    let mine: Vec<&TteRun> = runs.iter().filter(|r| r.site == site).collect();
    let included: Vec<f64> = mine
        .iter()
        .filter(|r| r.includable())
        .map(|r| r.tte_ms)
        .collect();
    let engine = mine
        .iter()
        .map(|r| r.engine.as_str())
        .find(|e| *e != "unknown")
        .unwrap_or("unknown")
        .to_string();
    TteStats {
        site: site.to_string(),
        engine,
        runs: mine.len(),
        n_in: included.len(),
        n_excluded_timeout: mine.iter().filter(|r| r.timed_out).count(),
        n_excluded_blocked: mine.iter().filter(|r| r.blocked).count(),
        n_excluded_nav: mine.iter().filter(|r| r.nav_failure).count(),
        med_ms: if included.is_empty() {
            None
        } else {
            Some(median_f64(&included))
        },
        p95_ms: if included.is_empty() {
            None
        } else {
            Some(percentile_f64(&included, 95.0))
        },
        censored: included.is_empty(),
    }
}

/// Overall med/p95 across the includable runs of a site list.
pub fn tte_overall(runs: &[TteRun]) -> (Option<f64>, Option<f64>, usize) {
    let included: Vec<f64> = runs
        .iter()
        .filter(|r| r.includable())
        .map(|r| r.tte_ms)
        .collect();
    if included.is_empty() {
        (None, None, 0)
    } else {
        (
            Some(median_f64(&included)),
            Some(percentile_f64(&included, 95.0)),
            included.len(),
        )
    }
}

// ===========================================================================
// Soak math (pure)
// ===========================================================================

/// Marginal per-tab cost from a sequential tab-open series.
///
/// `marginal_mb` is the sum of the saturating RSS deltas (identical to
/// `last − baseline` for a monotone series, and GC-reclaim safe), matching
/// `kyvelix-soak`'s "marginal total".
pub fn marginal_per_tab(baseline_kb: u64, rss_kb: &[u64]) -> (f64, f64) {
    let mut prev = baseline_kb;
    let mut total_kb: u64 = 0;
    for v in rss_kb {
        total_kb += v.saturating_sub(prev);
        prev = *v;
    }
    let marginal_mb = total_kb as f64 / 1024.0;
    let per_tab = if rss_kb.is_empty() {
        0.0
    } else {
        marginal_mb / rss_kb.len() as f64
    };
    (marginal_mb, per_tab)
}

/// Startup statistics.
#[derive(Debug, Clone, Copy, Default)]
pub struct StartupSummary {
    pub min_ms: f64,
    pub med_ms: f64,
    pub max_ms: f64,
    pub n: usize,
}

pub fn startup_summary(samples: &[f64]) -> StartupSummary {
    if samples.is_empty() {
        return StartupSummary::default();
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    StartupSummary {
        min_ms: sorted[0],
        med_ms: median_f64(samples),
        max_ms: *sorted.last().unwrap(),
        n: samples.len(),
    }
}

// ===========================================================================
// Configuration
// ===========================================================================

#[derive(Debug, Clone)]
pub struct VerifyConfig {
    /// Engine binary (explicit). Otherwise `--artifact DIR`/kyvelix.
    pub engine_bin: Option<PathBuf>,
    /// Release artifact directory containing the `kyvelix` engine bin.
    pub artifact_dir: Option<PathBuf>,
    pub port: u16,
    pub cycles: usize,
    pub tte_runs: usize,
    pub tabs: usize,
    pub startup_runs: usize,
    pub sites: Vec<AutoSite>,
    /// Run the `--js-backend` override assertions too.
    pub overrides: bool,
    pub site_timeout: Duration,
    pub retention_engine: String,
    pub soak_engine: String,
    pub json_out: Option<String>,
    pub profile: String,
    pub quiet: bool,
    /// W763A: run the engine-only fingerprint gate.
    pub fp_gate: bool,
    /// Personas the fingerprint gate probes (canvas/WebGL identity must differ
    /// across them).
    pub fp_personas: Vec<String>,
    /// Backends the fingerprint gate probes (QJS == JSC is a gate).
    pub fp_engines: Vec<String>,
    /// W763A: run the frame-realm perf gate.
    pub frame_gate: bool,
    pub frame_iframes: usize,
    pub frame_reps: usize,
    pub frame_engine: String,
    pub frame_total_budget_ms: f64,
    pub frame_per_realm_budget_ms: f64,
    /// Measure the `KYVELIX_PRELUDE_CACHE=0` arm too (evidence, not gated).
    pub frame_cache_off: bool,
}

impl Default for VerifyConfig {
    fn default() -> Self {
        Self {
            engine_bin: None,
            artifact_dir: None,
            port: std::env::var("KYVELIX_VERIFY_CDP_PORT")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(DEFAULT_VERIFY_CDP_PORT),
            cycles: DEFAULT_RETENTION_CYCLES,
            tte_runs: DEFAULT_TTE_RUNS,
            tabs: DEFAULT_SOAK_TABS,
            startup_runs: DEFAULT_STARTUP_RUNS,
            sites: AUTO_SITES.to_vec(),
            overrides: true,
            site_timeout: Duration::from_millis(DEFAULT_SITE_TIMEOUT_MS),
            retention_engine: "quickjs".to_string(),
            soak_engine: "quickjs".to_string(),
            json_out: None,
            profile: "full".to_string(),
            quiet: false,
            fp_gate: true,
            fp_personas: DEFAULT_FP_PERSONAS.iter().map(|s| s.to_string()).collect(),
            fp_engines: DEFAULT_FP_ENGINES.iter().map(|s| s.to_string()).collect(),
            frame_gate: true,
            frame_iframes: DEFAULT_FRAME_IFRAMES,
            frame_reps: DEFAULT_FRAME_REPS,
            frame_engine: DEFAULT_FRAME_ENGINE.to_string(),
            frame_total_budget_ms: DEFAULT_FRAME_TOTAL_BUDGET_MS,
            frame_per_realm_budget_ms: DEFAULT_FRAME_PER_REALM_BUDGET_MS,
            frame_cache_off: true,
        }
    }
}

impl VerifyConfig {
    /// The `smoke` profile: same arms, CI-sized (no live heavy-site timing
    /// claims beyond a single run, 20 retention cycles, 10 tabs).
    pub fn smoke(port: u16) -> Self {
        let names = ["example.com", "news.ycombinator.com", "usa.gov", "react.dev"];
        let mut cfg = VerifyConfig {
            port,
            cycles: 20,
            tte_runs: 1,
            tabs: 10,
            startup_runs: 3,
            profile: "smoke".to_string(),
            fp_personas: SMOKE_FP_PERSONAS.iter().map(|s| s.to_string()).collect(),
            frame_iframes: SMOKE_FRAME_IFRAMES,
            frame_reps: SMOKE_FRAME_REPS,
            frame_cache_off: false,
            ..Default::default()
        };
        cfg.sites = names.iter().filter_map(|n| auto_site(n)).collect();
        cfg
    }

    /// Fingerprint gate configuration derived from this run.
    pub fn fp_config(&self) -> FpGateConfig {
        FpGateConfig {
            personas: self.fp_personas.clone(),
            engines: self.fp_engines.clone(),
            worlds: DEFAULT_FP_WORLDS,
            quiet: self.quiet,
        }
    }

    /// Frame-realm gate configuration derived from this run.
    pub fn frame_config(&self) -> FrameGateConfig {
        FrameGateConfig {
            iframes: self.frame_iframes,
            reps: self.frame_reps,
            engine: self.frame_engine.clone(),
            total_budget_ms: self.frame_total_budget_ms,
            per_realm_budget_ms: self.frame_per_realm_budget_ms,
            plain_budget_ms: DEFAULT_PLAIN_BUDGET_MS,
            cache_off_arm: self.frame_cache_off,
            quiet: self.quiet,
        }
    }
}

pub const VERIFY_USAGE: &str = "\
kyvelix-gate-runner verify — one-command release verification (W753A)

  --artifact DIR       release artifact directory containing the engine bin
                       (default engine: DIR/kyvelix; also reads
                       source-commit.txt + kyvelix.sha256 for provenance)
  --engine-bin PATH    engine binary (overrides --artifact and WPT_ENGINE_BIN)
  --port P             CDP port used by every arm (default 10780)
  --profile NAME       full (default) | smoke (CI-sized)
  --sites a,b,c        auto-selection/TTE subset (default: all 7 matrix sites)
  --cycles N           retention cycles (default 200; smoke 20)
  --tte-runs N         TTE repetitions per site (default 3; smoke 1)
  --tabs N             soak tabs (default 100; smoke 10)
  --startup-runs N     startup repetitions (default 5; smoke 3)
  --no-overrides       skip the --js-backend override assertions
  --site-timeout-ms N  per-site extraction budget (default 30000)
  --retention-engine E quickjs (default) | jsc
  --soak-engine E      quickjs (default) | jsc
  --no-fp-gate         skip the W763A fingerprint gate
  --no-frame-gate      skip the W763A frame-realm perf gate
  --fp-personas a,b,c  personas the fingerprint gate probes
                       (default chrome131-win11,chrome131-linux,chrome131-android)
  --fp-engines a,b     backends the fingerprint gate probes (default quickjs,jsc)
  --frame-iframes N    iframes in the frame-heavy fixture (default 20; smoke 10)
  --frame-reps N       repetitions of the frame-heavy page (default 3; smoke 2)
  --frame-engine E     backend for the frame gate (default quickjs)
  --frame-budget-ms N  total budget for N iframes, quoted at 20 (default 9000;
                       4500 is the tight variant on a quiet host)
  --frame-per-realm-ms N  per-frame-realm budget (default 400; 250 tight)
  --no-frame-cache-off skip the KYVELIX_PRELUDE_CACHE=0 evidence arm
  --json PATH          write the JSON report (PATH `-` prints JSON to stdout
                       instead of the table)
  --quiet              suppress per-run progress lines

Exit codes: 0 = every arm passed, 1 = a verification claim failed,
2 = setup error (bad args, missing engine, port busy).";

/// Consume the value following `args[*i]`.
fn take_arg(args: &[String], i: &mut usize, what: &str) -> Result<String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .with_context(|| format!("{} needs a value", what))
}

/// Parse the args AFTER the `verify` subcommand.
pub fn parse_verify_args(args: &[String]) -> Result<Option<VerifyConfig>> {
    let mut cfg = VerifyConfig::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--artifact" => {
                cfg.artifact_dir = Some(PathBuf::from(take_arg(args, &mut i, "--artifact")?));
            }
            "--engine-bin" => {
                cfg.engine_bin = Some(PathBuf::from(take_arg(args, &mut i, "--engine-bin")?))
            }
            "--port" => {
                cfg.port = take_arg(args, &mut i, "--port")?
                    .parse()
                    .context("--port needs a port number")?
            }
            "--profile" => {
                let name = take_arg(args, &mut i, "--profile")?;
                match name.as_str() {
                    "full" => {}
                    "smoke" => {
                        let port = cfg.port;
                        let keep_bin = cfg.engine_bin.clone();
                        let keep_art = cfg.artifact_dir.clone();
                        let keep_json = cfg.json_out.clone();
                        // W763A: flags parsed before `--profile smoke` survive
                        // the profile swap (argument order must not matter).
                        let keep_fp = cfg.fp_gate;
                        let keep_frame = cfg.frame_gate;
                        let keep_quiet = cfg.quiet;
                        cfg = VerifyConfig::smoke(port);
                        cfg.engine_bin = keep_bin;
                        cfg.artifact_dir = keep_art;
                        cfg.json_out = keep_json;
                        cfg.fp_gate = keep_fp;
                        cfg.frame_gate = keep_frame;
                        cfg.quiet = keep_quiet;
                    }
                    other => anyhow::bail!("unknown profile '{}' (full | smoke)", other),
                }
            }
            "--sites" => {
                let list = take_arg(args, &mut i, "--sites")?;
                let mut sites = Vec::new();
                for name in list.split(',') {
                    if name.trim().is_empty() {
                        continue;
                    }
                    match auto_site(name) {
                        Some(s) => sites.push(s),
                        None => anyhow::bail!(
                            "unknown site '{}' (known: {})",
                            name,
                            AUTO_SITES.iter().map(|s| s.name).collect::<Vec<_>>().join(", ")
                        ),
                    }
                }
                if sites.is_empty() {
                    anyhow::bail!("--sites needs at least one site name");
                }
                cfg.sites = sites;
            }
            "--cycles" => {
                cfg.cycles = take_arg(args, &mut i, "--cycles")?
                    .parse()
                    .context("--cycles needs an integer")?
            }
            "--tte-runs" => {
                cfg.tte_runs = take_arg(args, &mut i, "--tte-runs")?
                    .parse()
                    .context("--tte-runs needs an integer")?
            }
            "--tabs" => {
                cfg.tabs = take_arg(args, &mut i, "--tabs")?
                    .parse()
                    .context("--tabs needs an integer")?
            }
            "--startup-runs" => {
                cfg.startup_runs = take_arg(args, &mut i, "--startup-runs")?
                    .parse()
                    .context("--startup-runs needs an integer")?
            }
            "--no-overrides" => cfg.overrides = false,
            "--site-timeout-ms" => {
                cfg.site_timeout = Duration::from_millis(
                    take_arg(args, &mut i, "--site-timeout-ms")?
                        .parse()
                        .context("--site-timeout-ms needs milliseconds")?,
                )
            }
            "--retention-engine" => {
                cfg.retention_engine = take_arg(args, &mut i, "--retention-engine")?
            }
            "--soak-engine" => cfg.soak_engine = take_arg(args, &mut i, "--soak-engine")?,
            "--no-fp-gate" => cfg.fp_gate = false,
            "--no-frame-gate" => cfg.frame_gate = false,
            "--fp-personas" => {
                let list = take_arg(args, &mut i, "--fp-personas")?;
                let mut personas = Vec::new();
                for name in list.split(',') {
                    let name = name.trim();
                    if !name.is_empty() {
                        personas.push(name.to_string());
                    }
                }
                if personas.is_empty() {
                    anyhow::bail!("--fp-personas needs at least one persona name");
                }
                cfg.fp_personas = personas;
            }
            "--fp-engines" => {
                let list = take_arg(args, &mut i, "--fp-engines")?;
                let mut engines = Vec::new();
                for name in list.split(',') {
                    let name = name.trim();
                    if !name.is_empty() {
                        engines.push(name.to_string());
                    }
                }
                if engines.is_empty() {
                    anyhow::bail!("--fp-engines needs at least one backend name");
                }
                cfg.fp_engines = engines;
            }
            "--frame-iframes" => {
                cfg.frame_iframes = take_arg(args, &mut i, "--frame-iframes")?
                    .parse()
                    .context("--frame-iframes needs an integer")?
            }
            "--frame-reps" => {
                cfg.frame_reps = take_arg(args, &mut i, "--frame-reps")?
                    .parse()
                    .context("--frame-reps needs an integer")?
            }
            "--frame-engine" => {
                cfg.frame_engine = take_arg(args, &mut i, "--frame-engine")?
            }
            "--frame-budget-ms" => {
                cfg.frame_total_budget_ms = take_arg(args, &mut i, "--frame-budget-ms")?
                    .parse()
                    .context("--frame-budget-ms needs milliseconds")?
            }
            "--frame-per-realm-ms" => {
                cfg.frame_per_realm_budget_ms = take_arg(args, &mut i, "--frame-per-realm-ms")?
                    .parse()
                    .context("--frame-per-realm-ms needs milliseconds")?
            }
            "--no-frame-cache-off" => cfg.frame_cache_off = false,
            "--json" => cfg.json_out = Some(take_arg(args, &mut i, "--json")?),
            "--quiet" => cfg.quiet = true,
            "--help" | "-h" => {
                println!("{}", VERIFY_USAGE);
                return Ok(None);
            }
            other => anyhow::bail!("unknown argument: {} ({})", other, VERIFY_USAGE),
        }
        i += 1;
    }
    if cfg.sites.is_empty() {
        anyhow::bail!("no sites selected");
    }
    Ok(Some(cfg))
}

// ===========================================================================
// Engine resolution + provenance
// ===========================================================================

/// Engine binary + provenance recorded in the report.
#[derive(Debug, Clone)]
pub struct EngineMeta {
    pub path: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub source_commit: Option<String>,
    pub source: String,
}

fn sha256_of(path: &Path) -> Option<String> {
    let out = Command::new("sha256sum").arg(path).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace().next().map(|s| s.to_string())
}

/// Resolve the engine binary and describe it. `--engine-bin` wins, then
/// `--artifact DIR/kyvelix`, then `WPT_ENGINE_BIN`.
pub fn resolve_engine_meta(cfg: &VerifyConfig) -> Result<EngineMeta> {
    let (path, source) = if let Some(bin) = &cfg.engine_bin {
        if !bin.is_file() {
            anyhow::bail!("--engine-bin {} does not exist", bin.display());
        }
        (bin.clone(), "explicit --engine-bin".to_string())
    } else if let Some(dir) = &cfg.artifact_dir {
        let bin = dir.join("kyvelix");
        if !bin.is_file() {
            anyhow::bail!("{} does not contain an executable `kyvelix`", dir.display());
        }
        (bin, "--artifact DIR/kyvelix".to_string())
    } else if let Some(pin) = crate::engine_resolve::engine_env_pin() {
        (PathBuf::from(pin), "WPT_ENGINE_BIN pin".to_string())
    } else {
        anyhow::bail!("no engine: pass --engine-bin PATH or --artifact DIR");
    };
    let size_bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let sha256 = sha256_of(&path).unwrap_or_else(|| "unknown".to_string());
    let source_commit = cfg
        .artifact_dir
        .as_ref()
        .and_then(|d| std::fs::read_to_string(d.join("source-commit.txt")).ok())
        .map(|s| s.trim().to_string())
        .or_else(|| {
            path.parent()
                .map(|d| d.join("source-commit.txt"))
                .and_then(|p| std::fs::read_to_string(p).ok())
                .map(|s| s.trim().to_string())
        });
    Ok(EngineMeta {
        path: path.display().to_string(),
        size_bytes,
        sha256,
        source_commit,
        source,
    })
}

/// Fail fast on a busy CDP port (another wave's engine must not be
/// accidentally reused or killed).
fn ensure_port_free(port: u16) -> Result<()> {
    use std::net::{SocketAddr, TcpStream};
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    match TcpStream::connect_timeout(&addr, Duration::from_millis(150)) {
        Ok(_) => anyhow::bail!(
            "port {} is already in use — another engine is running (pick --port)",
            port
        ),
        Err(_) => Ok(()),
    }
}

// ===========================================================================
// Engine log parsing (selector decision per target)
// ===========================================================================

/// Parse the per-navigation selector decisions out of an engine stderr log.
///
/// Two lines carry a decision (the last one for a target wins):
/// * `[backend] target=… backend=quickjs|jsc reason=… stale=…` (W145A, gated
///   by `KYVELIX_BACKEND_DEBUG`);
/// * `[W728A] heavy-js hint target=… backend=jsc …` (the heavy-JS auto hint).
pub fn parse_decisions(log: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in log.lines() {
        let at = line.find("target=");
        let bt = line.find("backend=");
        let (Some(at), Some(bt)) = (at, bt) else { continue };
        if !(line.starts_with("[backend]") || line.starts_with("[W728A]")) {
            continue;
        }
        let target: String = line[at + "target=".len()..]
            .chars()
            .take_while(|c| !c.is_whitespace())
            .collect();
        let backend: String = line[bt + "backend=".len()..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if !target.is_empty() && !backend.is_empty() {
            out.insert(target, backend);
        }
    }
    out
}

/// Identity for one run: the stack probe when it answers, else the selector
/// decision from the log, else `unknown`.
pub fn run_engine_identity(detected: &str, decision: &str) -> (String, &'static str) {
    if detected != "unknown" {
        return (detected.to_string(), "stack-probe");
    }
    if !decision.is_empty() && decision != "auto" {
        return (decision.to_string(), "selector-log");
    }
    ("unknown".to_string(), "none")
}

fn read_log(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn temp_log_path(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "kyvelix-verify-{}-{}.log",
        std::process::id(),
        tag
    ))
}

// ===========================================================================
// Arm 1: startup (spawn → /json/version)
// ===========================================================================

#[derive(Debug, Clone, Copy, Default)]
pub struct StartupSample {
    pub version_ms: f64,
    pub cdp_ready_ms: f64,
}

/// Measure one cold start: spawn the engine exactly as release docs do
/// (direct exec, no wrapper) and time `spawn → "DevTools listening"` and
/// `spawn → /json/version` (the M1 cold-start metric).
fn measure_startup_once(bin: &str, port: u16) -> Result<StartupSample> {
    use std::io::{BufRead, BufReader};
    use std::time::{Duration as D, Instant as I};

    let started = I::now();
    let mut child = Command::new(bin)
        .arg("--remote-debugging-port")
        .arg(port.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("spawning the engine {}", bin))?;
    let stdout = child.stdout.take().context("engine stdout was not piped")?;
    let reader = BufReader::new(stdout);
    let mut banner_ms = None;
    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        if line.contains("DevTools listening on") {
            banner_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
            break;
        }
        if started.elapsed() > D::from_secs(30) {
            let _ = child.kill();
            anyhow::bail!("engine did not print its DevTools banner in 30 s");
        }
    }
    let banner_ms = match banner_ms {
        Some(v) => v,
        None => {
            let _ = child.kill();
            anyhow::bail!("engine exited before the DevTools banner");
        }
    };
    let version_url = format!("http://127.0.0.1:{}/json/version", port);
    let resp = ureq::get(&version_url)
        .timeout(D::from_secs(30))
        .call();
    let cdp_ready_ms = started.elapsed().as_secs_f64() * 1000.0;
    let _ = child.kill();
    let _ = child.wait();
    let resp = resp.with_context(|| format!("/json/version on port {} failed", port))?;
    let body: Value = resp.into_json().context("/json/version body was not JSON")?;
    if body.get("Browser").is_none() || body.get("Protocol-Version").is_none() {
        anyhow::bail!("unexpected /json/version body: {}", body);
    }
    Ok(StartupSample {
        version_ms: banner_ms,
        cdp_ready_ms,
    })
}

fn measure_startup(cfg: &VerifyConfig, bin: &str) -> Result<Vec<StartupSample>> {
    let mut out = Vec::with_capacity(cfg.startup_runs);
    for n in 0..cfg.startup_runs {
        ensure_port_free(cfg.port)?;
        let s = measure_startup_once(bin, cfg.port)?;
        if !cfg.quiet {
            println!(
                "[verify] startup {}/{}: banner {:.2} ms, /json/version {:.2} ms",
                n + 1,
                cfg.startup_runs,
                s.version_ms,
                s.cdp_ready_ms
            );
        }
        out.push(s);
    }
    Ok(out)
}

// ===========================================================================
// Arm 2+3: auto engine selection + TTE (one engine, one target per run)
// ===========================================================================

/// One auto-selection assertion row.
#[derive(Debug, Clone)]
pub struct EngineAssertion {
    pub site: String,
    pub url: String,
    /// TTE predicate mode (`title-or-text` / `text-only`).
    pub predicate: &'static str,
    pub expected: String,
    pub detected: String,
    pub decision: String,
    pub source: &'static str,
    pub ok: bool,
    pub tte: TteStats,
}

/// Drive one navigation on a fresh target: nav → readiness (TTE) → block
/// classification → engine fingerprint → close.
async fn drive_tte_run(
    cdp: &mut CdpClient,
    site: &AutoSite,
    cfg: &VerifyConfig,
) -> Result<TteRun> {
    // Set the budgets BEFORE the first call: the previous run may have left
    // the client on the short post-timing probe timeouts.
    cdp.set_timeouts(cfg.site_timeout, cfg.site_timeout + Duration::from_secs(15));
    let target: String = cdp
        .call("Target.createTarget", json!({ "url": "about:blank" }), None)
        .await?
        .get("targetId")
        .and_then(|v| v.as_str())
        .context("Target.createTarget returned no targetId")?
        .to_string();
    let session: String = cdp
        .call(
            "Target.attachToTarget",
            json!({ "targetId": target, "flatten": true }),
            None,
        )
        .await?
        .get("sessionId")
        .and_then(|v| v.as_str())
        .context("Target.attachToTarget returned no sessionId")?
        .to_string();
    for method in ["Runtime.enable", "Page.enable"] {
        let _ = cdp.call(method, json!({}), Some(&session)).await;
    }

    let nav_send = Instant::now();
    let nav = cdp
        .call(
            "Page.navigate",
            json!({ "url": site.url }),
            Some(&session),
        )
        .await;
    let nav_failure = match &nav {
        Err(_) => true,
        Ok(v) => v.get("errorText").is_some(),
    };

    let mut found = false;
    let mut tte_ms = nav_send.elapsed().as_secs_f64() * 1000.0;
    let mut polls = 0u32;
    if !nav_failure {
        let contract = ReadinessContract {
            timeout: cfg.site_timeout.min(Duration::from_secs(30)),
            include_title: site.predicate.include_title(),
            ..ReadinessContract::default()
        };
        let ready = wait_for_ready_cached(cdp, &session, site.marker, nav_send, &contract).await;
        found = ready.outcome.found;
        tte_ms = ready.outcome.ready_ms;
        polls = ready.outcome.checks;
    }

    // Block / interstitial classification (post-timing, so it can never
    // inflate the TTE number).
    cdp.set_timeouts(Duration::from_secs(4), Duration::from_secs(5));
    let probe = probe_page_facts_detailed(cdp, &session).await;
    let facts: Option<PageFacts> = probe.facts;
    let verdict = facts.as_ref().map(classify_page).unwrap_or_default();
    let text_len = facts.as_ref().map(|f| f.text_len);

    // Engine fingerprint: one caught property read (~260 ms on JSC).
    cdp.set_timeouts(Duration::from_secs(3), Duration::from_secs(4));
    let detected = match cdp
        .call(
            "Runtime.evaluate",
            json!({ "expression": ENGINE_PROBE_EXPR, "returnByValue": true }),
            Some(&session),
        )
        .await
    {
        Ok(reply) => classify_engine_stack(
            reply
                .get("result")
                .and_then(|r| r.get("value"))
                .and_then(|v| v.as_str())
                .unwrap_or(""),
        ),
        Err(_) => "unknown",
    };

    let _ = cdp
        .call(
            "Target.closeTarget",
            json!({ "targetId": target.clone() }),
            None,
        )
        .await;

    Ok(TteRun {
        site: site.name.to_string(),
        url: site.url.to_string(),
        target: target.clone(),
        engine: detected.to_string(),
        decision: String::new(),
        tte_ms,
        timed_out: !found && !nav_failure,
        blocked: verdict.blocked,
        block_reason: verdict.block_reason.clone(),
        text_len,
        polls,
        nav_failure,
    })
}

/// Extraction-mode env every arm sets, so the engine behaves exactly like the
/// published scraping configuration (no paint, DOM-only selectors, nav-deadline
/// watchdog) regardless of the reviewer's shell.
const EXTRACTION_ENVS: &[(&str, &str)] = &[
    ("KYVELIX_EXTRACTION_MODE", "1"),
    ("KYVELIX_NAV_DEADLINE_MS", "20000"),
];

async fn run_tte_arm(cfg: &VerifyConfig, bin: &str) -> Result<Vec<TteRun>> {
    let log = temp_log_path("auto");
    let mut envs: Vec<(&str, &str)> = EXTRACTION_ENVS.to_vec();
    // Per-navigation selector decisions (W145A/W728A) land in the log.
    envs.push(("KYVELIX_BACKEND_DEBUG", "1"));
    let mut proc = EngineProcess::spawn_with_env_stderr_mode(
        bin,
        cfg.port,
        &[],
        &envs,
        &["KYVELIX_EXTRACTION_JSC"],
        StderrMode::File(log.clone()),
    )?;
    let mut cdp = CdpClient::connect(&proc.ws_url)
        .await
        .context("connecting to the auto-selection engine")?;
    for method in ["Runtime.enable", "Page.enable"] {
        let _ = cdp.call(method, json!({}), None).await;
    }

    let mut runs: Vec<TteRun> = Vec::new();
    for site in &cfg.sites {
        for n in 0..cfg.tte_runs {
            let run = match drive_tte_run(&mut cdp, site, cfg).await {
                Ok(r) => r,
                Err(e) => {
                    if !cfg.quiet {
                        eprintln!("[verify] {} run {}: {}", site.name, n + 1, e);
                    }
                    // A transport failure is a nav failure, never a TTE number.
                    TteRun {
                        site: site.name.to_string(),
                        url: site.url.to_string(),
                        target: String::new(),
                        engine: "unknown".to_string(),
                        decision: String::new(),
                        tte_ms: 0.0,
                        timed_out: false,
                        blocked: false,
                        block_reason: None,
                        text_len: None,
                        polls: 0,
                        nav_failure: true,
                    }
                }
            };
            if !cfg.quiet {
                println!(
                    "[verify] {:<20} run {}/{}: {} | TTE {:>8.1} ms{} | dom_txt {:?} | {}",
                    run.site,
                    n + 1,
                    cfg.tte_runs,
                    run.engine,
                    run.tte_ms,
                    if run.timed_out { " (TIMEOUT)" } else { "" },
                    run.text_len,
                    if run.blocked {
                        format!(
                            "BLOCKED ({})",
                            run.block_reason.clone().unwrap_or_default()
                        )
                    } else {
                        "ok".to_string()
                    }
                );
            }
            runs.push(run);
        }
    }
    proc.kill();

    // Attach the selector decision (last line per target wins: the heavy-js
    // hint is logged after the URL hook) and resolve the final identity.
    let decisions = parse_decisions(&read_log(&log));
    for run in runs.iter_mut() {
        let decision = decisions.get(&run.target).cloned().unwrap_or_default();
        let (identity, _source) = run_engine_identity(&run.engine, &decision);
        run.engine = identity;
        run.decision = decision;
    }
    Ok(runs)
}

/// Forced-backend assertions: `--js-backend` must still override the
/// heavy-JS auto hint in BOTH directions.
async fn run_override_arm(cfg: &VerifyConfig, bin: &str) -> Result<Vec<EngineAssertion>> {
    // (site, forced backend) — quickjs forced on a heavy page, jsc forced on
    // a light page.
    let cases: [(&str, &str); 2] = [("react.dev", "quickjs"), ("example.com", "jsc")];
    let mut out = Vec::new();
    for (site_name, forced) in cases {
        let Some(site) = auto_site(site_name) else {
            continue;
        };
        ensure_port_free(cfg.port)?;
        let log = temp_log_path(&format!("force-{}", forced));
        let mut envs: Vec<(&str, &str)> = EXTRACTION_ENVS.to_vec();
        envs.push(("KYVELIX_BACKEND_DEBUG", "1"));
        let mut proc = EngineProcess::spawn_with_env_stderr_mode(
            bin,
            cfg.port,
            &["--js-backend", forced],
            &envs,
            &["KYVELIX_EXTRACTION_JSC"],
            StderrMode::File(log.clone()),
        )?;
        let mut cdp = CdpClient::connect(&proc.ws_url)
            .await
            .context("connecting to the forced-backend engine")?;
        let _ = cdp.call("Runtime.enable", json!({}), None).await;
        let _ = cdp.call("Page.enable", json!({}), None).await;
        let run = drive_tte_run(&mut cdp, &site, cfg).await;
        proc.kill();
        let decisions = parse_decisions(&read_log(&log));
        let run = match run {
            Ok(r) => r,
            Err(e) => {
                if !cfg.quiet {
                    eprintln!("[verify] override {}/{}: {}", site_name, forced, e);
                }
                TteRun {
                    site: site.name.to_string(),
                    url: site.url.to_string(),
                    target: String::new(),
                    engine: "unknown".to_string(),
                    decision: String::new(),
                    tte_ms: 0.0,
                    timed_out: false,
                    blocked: false,
                    block_reason: None,
                    text_len: None,
                    polls: 0,
                    nav_failure: true,
                }
            }
        };
        let decision = decisions.get(&run.target).cloned().unwrap_or_default();
        let (identity, source) = run_engine_identity(&run.engine, &decision);
        let ok = identity == forced;
        if !cfg.quiet {
            println!(
                "[verify] override {} --js-backend {} → {} ({}) {}",
                site_name,
                forced,
                identity,
                source,
                if ok { "ok" } else { "MISMATCH" }
            );
        }
        out.push(EngineAssertion {
            site: site.name.to_string(),
            url: site.url.to_string(),
            predicate: site.predicate.as_str(),
            expected: forced.to_string(),
            detected: identity,
            decision,
            source,
            ok,
            tte: tte_stats(&site.name, std::slice::from_ref(&run)),
        });
    }
    Ok(out)
}

// ===========================================================================
// Arm 4: sequential retention
// ===========================================================================

#[derive(Debug, Clone)]
pub struct RetentionArm {
    pub engine: String,
    pub site: String,
    pub cycles: usize,
    pub baseline_mb: f64,
    pub end_mb: f64,
    pub end_hwm_mb: f64,
    pub rss_kb: Vec<u64>,
    pub per_100_delta_mb: Vec<f64>,
    pub verdict: RetentionVerdict,
    pub counters: CycleCounters,
}

async fn run_retention_arm(cfg: &VerifyConfig, bin: &str) -> Result<RetentionArm> {
    let engine = cfg.retention_engine.clone();
    let Some(site) = auto_site(RETENTION_SITE) else {
        anyhow::bail!("retention site {} is not in the matrix", RETENTION_SITE);
    };
    ensure_port_free(cfg.port)?;
    let log = temp_log_path("retention");
    let mut proc = EngineProcess::spawn_with_env_stderr_mode(
        bin,
        cfg.port,
        &["--js-backend", engine.as_str()],
        EXTRACTION_ENVS,
        &["KYVELIX_EXTRACTION_JSC", "KYVELIX_BACKEND_DEBUG"],
        StderrMode::File(log),
    )?;
    let mut cdp = CdpClient::connect(&proc.ws_url)
        .await
        .context("connecting to the retention engine")?;
    for method in ["Runtime.enable", "Page.enable"] {
        let _ = cdp.call(method, json!({}), None).await;
    }
    cdp.set_timeouts(Duration::from_secs(30), Duration::from_secs(60));

    let baseline = read_rss_sample(proc.pid).unwrap_or_default();
    let mut counters = CycleCounters::default();
    let mut series: Vec<u64> = Vec::with_capacity(cfg.cycles);

    for idx in 1..=cfg.cycles {
        counters.begin_cycle();
        let target = match cdp
            .call("Target.createTarget", json!({ "url": "about:blank" }), None)
            .await
            .ok()
            .and_then(|v| v.get("targetId").and_then(|t| t.as_str()).map(String::from))
        {
            Some(t) => t,
            None => {
                counters.create_failures += 1;
                continue;
            }
        };
        let session = match cdp
            .call(
                "Target.attachToTarget",
                json!({ "targetId": target.clone(), "flatten": true }),
                None,
            )
            .await
            .ok()
            .and_then(|v| v.get("sessionId").and_then(|s| s.as_str()).map(String::from))
        {
            Some(s) => s,
            None => {
                counters.create_failures += 1;
                let _ = cdp
                    .call("Target.closeTarget", json!({ "targetId": target }), None)
                    .await;
                continue;
            }
        };
        for method in ["Runtime.enable", "Page.enable"] {
            let _ = cdp.call(method, json!({}), Some(&session)).await;
        }

        let nav = cdp
            .call("Page.navigate", json!({ "url": site.url }), Some(&session))
            .await;
        let nav_ok = match &nav {
            Ok(v) => v.get("errorText").is_none(),
            Err(_) => false,
        };
        if !nav_ok {
            counters.nav_failures += 1;
        } else {
            tokio::time::sleep(Duration::from_millis(80)).await;
            // The nav-idle barrier. `ready:false` is the documented reply for
            // a script-bearing page — recorded as a poll, never as a failure.
            match cdp
                .call(
                    "Kyvelix.ready",
                    json!({ "marker": site.marker }),
                    Some(&session),
                )
                .await
            {
                Ok(v) => {
                    let ready = v.get("ready").and_then(|r| r.as_bool()).unwrap_or(false);
                    counters.observe_ready(if ready {
                        ReadyObservation::Ready
                    } else {
                        ReadyObservation::AnsweredNotReady
                    });
                }
                Err(_) => counters.observe_ready(ReadyObservation::Timeout),
            }
            match cdp
                .call("Kyvelix.extract", json!({}), Some(&session))
                .await
            {
                Ok(v) => counters.observe_extract(Ok(v.get("text").and_then(|t| t.as_str()))),
                Err(_) => counters.observe_extract(Err(())),
            }
        }

        let sample = read_rss_sample(proc.pid).unwrap_or_default();
        series.push(sample.rss_kb);

        if cdp
            .call("Target.closeTarget", json!({ "targetId": target }), None)
            .await
            .is_err()
        {
            counters.close_failures += 1;
        }

        if !cfg.quiet && (idx % 20 == 0 || idx == cfg.cycles) {
            println!(
                "[verify] retention {}/{}: RSS {:.1} MB (VmHWM {:.1} MB), ready_timeout {}, extract_empty {}",
                idx,
                cfg.cycles,
                sample.rss_mb(),
                sample.hwm_mb(),
                counters.ready_timeout,
                counters.extract_empty
            );
        }
    }

    let final_sample = read_rss_sample(proc.pid).unwrap_or_default();
    proc.kill();

    let require_plateau = engine == "quickjs";
    let verdict = evaluate_retention(
        &series,
        baseline.rss_kb,
        &RetentionThresholds::default(),
        require_plateau,
    );
    Ok(RetentionArm {
        engine,
        site: site.name.to_string(),
        cycles: series.len(),
        baseline_mb: baseline.rss_mb(),
        end_mb: final_sample.rss_mb(),
        end_hwm_mb: final_sample.hwm_mb(),
        per_100_delta_mb: per_block_deltas_mb(&series, baseline.rss_kb, 100),
        rss_kb: series,
        verdict,
        counters,
    })
}

// ===========================================================================
// Arm 5: 100-tab soak
// ===========================================================================

#[derive(Debug, Clone)]
pub struct SoakArm {
    pub engine: String,
    pub tabs: usize,
    pub baseline_mb: f64,
    pub high_water_mb: f64,
    pub marginal_mb: f64,
    pub mb_per_tab: f64,
    pub nav_failures: usize,
    pub budget_mb: f64,
    pub pass: bool,
}

async fn run_soak_arm(cfg: &VerifyConfig, bin: &str) -> Result<SoakArm> {
    let engine = cfg.soak_engine.clone();
    ensure_port_free(cfg.port)?;
    let log = temp_log_path("soak");
    let mut proc = EngineProcess::spawn_with_env_stderr_mode(
        bin,
        cfg.port,
        &["--js-backend", engine.as_str()],
        EXTRACTION_ENVS,
        &["KYVELIX_EXTRACTION_JSC", "KYVELIX_BACKEND_DEBUG"],
        StderrMode::File(log),
    )?;
    let mut cdp = CdpClient::connect(&proc.ws_url)
        .await
        .context("connecting to the soak engine")?;
    for method in ["Runtime.enable", "Page.enable"] {
        let _ = cdp.call(method, json!({}), None).await;
    }
    let baseline = read_rss_sample(proc.pid).unwrap_or_default();
    let corpus = data_corpus();
    let mut series: Vec<u64> = Vec::with_capacity(cfg.tabs);
    let mut nav_failures = 0usize;

    for idx in 1..=cfg.tabs {
        let entry = &corpus[(idx - 1) % corpus.len()];
        let target = cdp
            .call("Target.createTarget", json!({ "url": "about:blank" }), None)
            .await?
            .get("targetId")
            .and_then(|t| t.as_str())
            .context("soak createTarget returned no targetId")?
            .to_string();
        let session = cdp
            .call(
                "Target.attachToTarget",
                json!({ "targetId": target, "flatten": true }),
                None,
            )
            .await?
            .get("sessionId")
            .and_then(|s| s.as_str())
            .context("soak attachToTarget returned no sessionId")?
            .to_string();
        let _ = cdp.call("Runtime.enable", json!({}), Some(&session)).await;
        let nav = cdp
            .call("Page.navigate", json!({ "url": entry.url }), Some(&session))
            .await;
        let mut nav_ok = matches!(&nav, Ok(v) if v.get("errorText").is_none());
        if nav_ok {
            if cdp
                .wait_for_event("Page.domContentEventFired", Duration::from_secs(20))
                .await
                .is_err()
            {
                nav_ok = false;
            }
        }
        if !nav_ok {
            nav_failures += 1;
        }
        let sample = read_rss_sample(proc.pid).unwrap_or_default();
        series.push(sample.rss_kb);
        if !cfg.quiet && (idx % 10 == 0 || idx == cfg.tabs) {
            println!(
                "[verify] soak {}/{} tabs: RSS {:.1} MB (VmHWM {:.1} MB), nav failures {}",
                idx,
                cfg.tabs,
                sample.rss_mb(),
                sample.hwm_mb(),
                nav_failures
            );
        }
    }
    let final_sample = read_rss_sample(proc.pid).unwrap_or_default();
    proc.kill();

    let (marginal_mb, mb_per_tab) = marginal_per_tab(baseline.rss_kb, &series);
    let high_water_mb = (series.iter().copied().max().unwrap_or(0))
        .max(final_sample.hwm_kb)
        .max(final_sample.rss_kb) as f64
        / 1024.0;
    let budget_mb = 2048.0;
    let pass = series.len() == cfg.tabs && nav_failures == 0 && high_water_mb <= budget_mb;
    Ok(SoakArm {
        engine,
        tabs: series.len(),
        baseline_mb: baseline.rss_mb(),
        high_water_mb,
        marginal_mb,
        mb_per_tab,
        nav_failures,
        budget_mb,
        pass,
    })
}

// ===========================================================================
// Report
// ===========================================================================

/// One named check in the verdict table.
#[derive(Debug, Clone)]
pub struct Check {
    pub name: String,
    pub pass: bool,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct VerifyReport {
    pub engine: EngineMeta,
    pub profile: String,
    pub port: u16,
    pub startup_version: StartupSummary,
    pub startup_cdp: StartupSummary,
    pub startup_samples: Vec<StartupSample>,
    /// W763A engine-only fingerprint gate (absent when `--no-fp-gate`).
    pub fp: Option<FpGateReport>,
    /// W763A frame-realm perf gate (absent when `--no-frame-gate`).
    pub frame: Option<FrameGateReport>,
    pub runs: Vec<TteRun>,
    pub site_stats: Vec<TteStats>,
    pub auto: Vec<EngineAssertion>,
    pub overrides: Vec<EngineAssertion>,
    pub retention: RetentionArm,
    pub soak: SoakArm,
    pub checks: Vec<Check>,
    pub failures: Vec<String>,
}

impl VerifyReport {
    pub fn pass(&self) -> bool {
        self.failures.is_empty() && self.checks.iter().all(|c| c.pass)
    }
}

/// Build the auto-selection assertions from a run set (expected engine per
/// site from the matrix).
fn build_assertions(sites: &[AutoSite], runs: &[TteRun]) -> Vec<EngineAssertion> {
    let mut out = Vec::new();
    for site in sites {
        let stats = tte_stats(site.name, runs);
        let mine: Vec<&TteRun> = runs.iter().filter(|r| r.site == site.name).collect();
        let engine = mine
            .iter()
            .map(|r| r.engine.as_str())
            .find(|e| *e != "unknown")
            .unwrap_or("unknown")
            .to_string();
        let decision = mine
            .iter()
            .map(|r| r.decision.as_str())
            .find(|d| !d.is_empty())
            .unwrap_or("")
            .to_string();
        let source = if engine == "unknown" { "none" } else { "stack-probe" };
        out.push(EngineAssertion {
            site: site.name.to_string(),
            url: site.url.to_string(),
            predicate: site.predicate.as_str(),
            expected: site.expect.as_str().to_string(),
            detected: engine.clone(),
            decision,
            source,
            ok: site.expect.matches(&engine),
            tte: stats,
        });
    }
    out
}

fn fmt_opt(v: Option<f64>, unit: &str) -> String {
    match v {
        Some(x) => format!("{:.1}{}", x, unit),
        None => "—".to_string(),
    }
}

/// Compact table for the terminal (the JSON is the machine form).
pub fn render_verify_table(rep: &VerifyReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "==== KYVELIX VERIFY ({}) — profile {} — port {} ====\n",
        VERIFY_WAVE, rep.profile, rep.port
    ));
    out.push_str(&format!(
        "engine   : {} ({} B, sha256 {}, {})\n",
        rep.engine.path,
        rep.engine.size_bytes,
        &rep.engine.sha256[..rep.engine.sha256.len().min(12)],
        rep.engine.source
    ));
    if let Some(c) = &rep.engine.source_commit {
        out.push_str(&format!("commit   : {}\n", c));
    }
    out.push_str("\n[1] STARTUP (spawn → /json/version)\n");
    out.push_str(&format!(
        "    banner  min {:.2} / med {:.2} / max {:.2} ms (n={})\n",
        rep.startup_version.min_ms,
        rep.startup_version.med_ms,
        rep.startup_version.max_ms,
        rep.startup_version.n
    ));
    out.push_str(&format!(
        "    CDP     min {:.2} / med {:.2} / max {:.2} ms   gate ≤150 ms\n",
        rep.startup_cdp.min_ms, rep.startup_cdp.med_ms, rep.startup_cdp.max_ms
    ));

    if let Some(fp) = &rep.fp {
        out.push_str(&render_fp_section(fp));
    }
    if let Some(frame) = &rep.frame {
        out.push_str(&render_frame_section(frame));
    }

    out.push_str("\n[4] AUTO ENGINE SELECTION (heavy-JS hint W728A)\n");
    out.push_str("    site                 expected  detected  predicate      decision  src          ok\n");
    for a in &rep.auto {
        out.push_str(&format!(
            "    {:<20} {:<9} {:<9} {:<14} {:<9} {:<12} {}\n",
            a.site,
            a.expected,
            a.detected,
            a.predicate,
            if a.decision.is_empty() { "—" } else { a.decision.as_str() },
            a.source,
            if a.ok { "ok" } else { "MISMATCH" }
        ));
    }
    if !rep.overrides.is_empty() {
        out.push_str("    --js-backend override arm\n");
        for a in &rep.overrides {
            out.push_str(&format!(
                "    {:<20} forced {:<9} → {:<9} {}\n",
                a.site,
                a.expected,
                a.detected,
                if a.ok { "ok" } else { "MISMATCH" }
            ));
        }
    }

    out.push_str("\n[5] TTE med/p95 (timed-out + blocked runs EXCLUDED)\n");
    out.push_str("    site                 engine   n   med ms    p95 ms   excl(t/b/nav)\n");
    for s in &rep.site_stats {
        out.push_str(&format!(
            "    {:<20} {:<8} {:>2}   {:>8}  {:>8}   {}/{}/{}{}\n",
            s.site,
            s.engine,
            s.n_in,
            fmt_opt(s.med_ms, ""),
            fmt_opt(s.p95_ms, ""),
            s.n_excluded_timeout,
            s.n_excluded_blocked,
            s.n_excluded_nav,
            if s.censored { "  CENSORED" } else { "" }
        ));
    }
    let (med, p95, n) = tte_overall(&rep.runs);
    out.push_str(&format!(
        "    overall              —      {:>2}   {:>8}  {:>8}\n",
        n,
        fmt_opt(med, ""),
        fmt_opt(p95, "")
    ));

    out.push_str(&format!(
        "\n[6] RETENTION ({} · {} · {} cycles, one process)\n",
        rep.retention.engine, rep.retention.site, rep.retention.cycles
    ));
    out.push_str(&format!(
        "    RSS {:.1} → {:.1} MB (HWM {:.1}) · per-100 Δ MB [{}] · tail-50 {:.3} MB/cyc · all {:.3}\n",
        rep.retention.baseline_mb,
        rep.retention.end_mb,
        rep.retention.end_hwm_mb,
        rep.retention
            .per_100_delta_mb
            .iter()
            .map(|d| format!("{:+.1}", d))
            .collect::<Vec<_>>()
            .join(", "),
        rep.retention.verdict.tail_slope_mb,
        rep.retention.verdict.all_slope_mb
    ));
    out.push_str(&format!(
        "    verdict {} · ready_polls {} · ready_timeout {} · nav_failures {} · extract_failures {} · extract_empty {}\n",
        rep.retention.verdict.class.as_str(),
        rep.retention.counters.ready_polls,
        rep.retention.counters.ready_timeout,
        rep.retention.counters.nav_failures,
        rep.retention.counters.extract_failures,
        rep.retention.counters.extract_empty
    ));

    out.push_str(&format!(
        "\n[7] 100-TAB SOAK ({} tabs · {} · data: corpus)\n",
        rep.soak.tabs, rep.soak.engine
    ));
    out.push_str(&format!(
        "    baseline {:.1} MB · high-water {:.1} MB (budget {:.0}) · marginal {:.1} MB · {:.0} kB/tab · nav failures {}\n",
        rep.soak.baseline_mb,
        rep.soak.high_water_mb,
        rep.soak.budget_mb,
        rep.soak.marginal_mb,
        rep.soak.mb_per_tab * 1024.0,
        rep.soak.nav_failures
    ));

    out.push_str("\n[8] CHECKS\n");
    for c in &rep.checks {
        out.push_str(&format!(
            "    {:<28} {}   {}\n",
            c.name,
            if c.pass { "PASS" } else { "FAIL" },
            c.detail
        ));
    }
    out.push_str(&format!(
        "\nVERDICT: {}\n",
        if rep.pass() { "PASS" } else { "FAIL" }
    ));
    for f in &rep.failures {
        out.push_str(&format!("  failure: {}\n", f));
    }
    out
}

pub fn verify_json(rep: &VerifyReport) -> Value {
    let runs: Vec<Value> = rep
        .runs
        .iter()
        .map(|r| {
            json!({
                "site": r.site,
                "url": r.url,
                "target": r.target,
                "engine": r.engine,
                "decision": r.decision,
                "tte_ms": r.tte_ms,
                "timed_out": r.timed_out,
                "blocked": r.blocked,
                "block_reason": r.block_reason,
                "text_len": r.text_len,
                "polls": r.polls,
                "nav_failure": r.nav_failure,
                "included_in_stats": r.includable(),
            })
        })
        .collect();
    let stats: Vec<Value> = rep
        .site_stats
        .iter()
        .map(|s| {
            json!({
                "site": s.site,
                "engine": s.engine,
                "runs": s.runs,
                "n_included": s.n_in,
                "n_excluded_timeout": s.n_excluded_timeout,
                "n_excluded_blocked": s.n_excluded_blocked,
                "n_excluded_nav": s.n_excluded_nav,
                "med_ms": s.med_ms,
                "p95_ms": s.p95_ms,
                "censored": s.censored,
            })
        })
        .collect();
    let assertions = |list: &[EngineAssertion]| -> Vec<Value> {
        list.iter()
            .map(|a| {
                json!({
                    "site": a.site,
                    "url": a.url,
                    "predicate": a.predicate,
                    "expected": a.expected,
                    "detected": a.detected,
                    "decision": a.decision,
                    "identity_source": a.source,
                    "ok": a.ok,
                })
            })
            .collect()
    };
    let (med, p95, n) = tte_overall(&rep.runs);
    // W763A: the two regression gates, absent when disabled.
    let fingerprint = rep.fp.as_ref().map(fp_json);
    let frame_realms = rep.frame.as_ref().map(frame_json);
    json!({
        "wave": VERIFY_WAVE,
        "profile": rep.profile,
        "port": rep.port,
        "engine": {
            "path": rep.engine.path,
            "size_bytes": rep.engine.size_bytes,
            "sha256": rep.engine.sha256,
            "source_commit": rep.engine.source_commit,
            "source": rep.engine.source,
        },
        "startup": {
            "runs": rep.startup_samples.len(),
            "banner_ms": {
                "min": rep.startup_version.min_ms,
                "med": rep.startup_version.med_ms,
                "max": rep.startup_version.max_ms,
            },
            "cdp_ready_ms": {
                "min": rep.startup_cdp.min_ms,
                "med": rep.startup_cdp.med_ms,
                "max": rep.startup_cdp.max_ms,
            },
        },
        "engine_selection": {
            "auto": assertions(&rep.auto),
            "overrides": assertions(&rep.overrides),
            "pass": rep.auto.iter().all(|a| a.ok) && rep.overrides.iter().all(|a| a.ok),
        },
        "fingerprint": fingerprint,
        "frame_realms": frame_realms,
        "tte": {
            "runs": runs,
            "sites": stats,
            "overall": { "n": n, "med_ms": med, "p95_ms": p95 },
            "exclusion_policy": "timed_out and blocked and nav_failure runs are excluded from med/p95",
        },
        "retention": {
            "engine": rep.retention.engine,
            "site": rep.retention.site,
            "cycles": rep.retention.cycles,
            "baseline_mb": rep.retention.baseline_mb,
            "end_mb": rep.retention.end_mb,
            "end_hwm_mb": rep.retention.end_hwm_mb,
            "rss_kb": rep.retention.rss_kb,
            "per_100_delta_mb": rep.retention.per_100_delta_mb,
            "tail_slope_mb_per_cycle": rep.retention.verdict.tail_slope_mb,
            "all_slope_mb_per_cycle": rep.retention.verdict.all_slope_mb,
            "verdict": rep.retention.verdict.class.as_str(),
            "pass": rep.retention.verdict.pass,
            "counters": rep.retention.counters.to_json(),
        },
        "soak": {
            "engine": rep.soak.engine,
            "tabs": rep.soak.tabs,
            "baseline_mb": rep.soak.baseline_mb,
            "high_water_mb": rep.soak.high_water_mb,
            "marginal_mb": rep.soak.marginal_mb,
            "mb_per_tab": rep.soak.mb_per_tab,
            "nav_failures": rep.soak.nav_failures,
            "budget_mb": rep.soak.budget_mb,
            "pass": rep.soak.pass,
        },
        "checks": rep.checks.iter().map(|c| json!({
            "name": c.name, "pass": c.pass, "detail": c.detail
        })).collect::<Vec<_>>(),
        "failures": rep.failures,
        "pass": rep.pass(),
    })
}

// ===========================================================================
// Runner
// ===========================================================================

fn check(name: &str, pass: bool, detail: String) -> Check {
    Check {
        name: name.to_string(),
        pass,
        detail,
    }
}

/// Run every arm and assemble the report.
pub async fn run_verify(cfg: VerifyConfig) -> Result<VerifyReport> {
    let engine = resolve_engine_meta(&cfg)?;
    let bin = engine.path.clone();
    if !cfg.quiet {
        println!(
            "[verify] engine {} ({} B, sha256 {}…) — {}",
            bin,
            engine.size_bytes,
            &engine.sha256[..engine.sha256.len().min(12)],
            engine.source
        );
        if let Some(c) = &engine.source_commit {
            println!("[verify] artifact source-commit {}", c);
        }
    }

    let startup_samples = measure_startup(&cfg, &bin)?;
    let versions: Vec<f64> = startup_samples.iter().map(|s| s.version_ms).collect();
    let cdp_ready: Vec<f64> = startup_samples.iter().map(|s| s.cdp_ready_ms).collect();
    let startup_version = startup_summary(&versions);
    let startup_cdp = startup_summary(&cdp_ready);

    // W763A: the two newest regression gates. Both run from an in-process
    // loopback fixture server (embedded pages), before the long network arms, so
    // they are measured on an otherwise idle engine and reviewer machine.
    let fixture = if cfg.fp_gate || cfg.frame_gate {
        Some(ProbeServer::start().context("starting the W763A fixture server")?)
    } else {
        None
    };
    ensure_port_free(cfg.port)?;
    let fp = match (fixture.as_ref(), cfg.fp_gate) {
        (Some(server), true) => Some(
            crate::verify_fp::run_fp_gate(cfg.fp_config(), &bin, cfg.port, server)
                .await
                .context("running the fingerprint gate")?,
        ),
        _ => None,
    };
    ensure_port_free(cfg.port)?;
    let frame = match (fixture.as_ref(), cfg.frame_gate) {
        (Some(server), true) => Some(
            crate::verify_frame::run_frame_gate(cfg.frame_config(), &bin, cfg.port, server)
                .await
                .context("running the frame-realm gate")?,
        ),
        _ => None,
    };
    drop(fixture);

    let runs = run_tte_arm(&cfg, &bin).await?;
    let auto = build_assertions(&cfg.sites, &runs);
    let site_stats: Vec<TteStats> = cfg.sites.iter().map(|s| tte_stats(s.name, &runs)).collect();
    let overrides = if cfg.overrides {
        run_override_arm(&cfg, &bin).await?
    } else {
        Vec::new()
    };
    let retention = run_retention_arm(&cfg, &bin).await?;
    let soak = run_soak_arm(&cfg, &bin).await?;

    // ---- checks ----------------------------------------------------------
    let mut checks = Vec::new();
    let mut failures = Vec::new();

    checks.push(check(
        "startup",
        startup_cdp.med_ms <= 150.0,
        format!(
            "CDP-ready med {:.2} ms (≤150)",
            startup_cdp.med_ms
        ),
    ));

    // ---- W763A: fingerprint gate ----------------------------------------
    if let Some(fp) = &fp {
        for c in &fp.checks {
            checks.push(check(
                &format!("fingerprint/{}", c.name),
                c.pass,
                c.detail.clone(),
            ));
        }
        failures.extend(fp.failures());
    }
    // ---- W763A: frame-realm gate ----------------------------------------
    if let Some(frame) = &frame {
        for c in &frame.checks {
            checks.push(check(
                &format!("frame-realms/{}", c.name),
                c.pass,
                c.detail.clone(),
            ));
        }
        failures.extend(frame.failures());
    }
    let auto_ok = auto.iter().all(|a| a.ok);
    checks.push(check(
        "auto-engine-selection",
        auto_ok,
        format!(
            "{}/{} sites matched the matrix",
            auto.iter().filter(|a| a.ok).count(),
            auto.len()
        ),
    ));
    if !auto_ok {
        for a in auto.iter().filter(|a| !a.ok) {
            failures.push(format!(
                "{}: expected {}, observed {} (decision '{}', source {})",
                a.site, a.expected, a.detected, a.decision, a.source
            ));
        }
    }
    if !overrides.is_empty() {
        let ov_ok = overrides.iter().all(|o| o.ok);
        checks.push(check(
            "js-backend-override",
            ov_ok,
            format!(
                "{}/{} forced arms matched",
                overrides.iter().filter(|o| o.ok).count(),
                overrides.len()
            ),
        ));
        if !ov_ok {
            for o in overrides.iter().filter(|o| !o.ok) {
                failures.push(format!(
                    "override {}: forced {}, observed {}",
                    o.site, o.expected, o.detected
                ));
            }
        }
    }
    // TTE is informational, but every light site must produce at least one
    // includable observation (a censored light site means extraction broke).
    let light_censored: Vec<&str> = site_stats
        .iter()
        .filter(|s| {
            s.censored
                && cfg
                    .sites
                    .iter()
                    .any(|site| site.name == s.site.as_str() && site.expect == EngineExpect::QuickJs)
        })
        .map(|s| s.site.as_str())
        .collect();
    checks.push(check(
        "tte",
        light_censored.is_empty(),
        format!(
            "{} includable run(s); censored light sites: {}",
            tte_overall(&runs).2,
            if light_censored.is_empty() {
                "none".to_string()
            } else {
                light_censored.join(",")
            }
        ),
    ));
    for s in &light_censored {
        failures.push(format!("light site {} produced no includable TTE run", s));
    }

    let ret_pass = retention.verdict.pass && retention.counters.healthy();
    checks.push(check(
        "retention",
        ret_pass,
        format!(
            "{} {} · {:.1}→{:.1} MB · tail {:.3} MB/cyc · ready_timeout {}",
            retention.verdict.class.as_str(),
            retention.engine,
            retention.baseline_mb,
            retention.end_mb,
            retention.verdict.tail_slope_mb,
            retention.counters.ready_timeout
        ),
    ));
    for r in &retention.verdict.reasons {
        failures.push(format!("retention: {}", r));
    }
    if !retention.counters.healthy() {
        failures.push(format!(
            "retention counters: nav {}, ready_timeout {}, extract {}, create {}, close {}",
            retention.counters.nav_failures,
            retention.counters.ready_timeout,
            retention.counters.extract_failures,
            retention.counters.create_failures,
            retention.counters.close_failures
        ));
    }
    checks.push(check(
        "soak",
        soak.pass,
        format!(
            "{} tabs · {:.0} kB/tab · high-water {:.1} MB / {:.0} MB",
            soak.tabs,
            soak.mb_per_tab * 1024.0,
            soak.high_water_mb,
            soak.budget_mb
        ),
    ));
    if !soak.pass {
        failures.push(format!(
            "soak: {} tabs, {} nav failures, high-water {:.1} MB",
            soak.tabs, soak.nav_failures, soak.high_water_mb
        ));
    }

    Ok(VerifyReport {
        engine,
        profile: cfg.profile,
        port: cfg.port,
        startup_version,
        startup_cdp,
        startup_samples,
        fp,
        frame,
        runs,
        site_stats,
        auto,
        overrides,
        retention,
        soak,
        checks,
        failures,
    })
}

/// `kyvelix-gate-runner probe-gates …` entry point: the two W763A regression
/// gates only (no TTE / retention / soak), so a fast CI job can pin exactly the
/// regressions that shipped. Returns the process exit code (0 / 1 / 2).
pub fn gates_main(args: &[String]) -> i32 {
    let cfg = match parse_verify_args(args) {
        Ok(Some(cfg)) => cfg,
        Ok(None) => return 0,
        Err(e) => {
            eprintln!("[gates] argument error: {}\n{}", e, VERIFY_USAGE);
            return 2;
        }
    };
    let engine = match resolve_engine_meta(&cfg) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("[gates] setup error: {:#}", e);
            return 2;
        }
    };
    let bin = engine.path.clone();
    println!(
        "==== KYVELIX REGRESSION GATES (W763A) — profile {} — port {} ====",
        cfg.profile, cfg.port
    );
    println!(
        "engine   : {} ({} B, sha256 {})",
        engine.path,
        engine.size_bytes,
        &engine.sha256[..engine.sha256.len().min(12)]
    );
    if let Some(c) = &engine.source_commit {
        println!("commit   : {}", c);
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[gates] failed to build the tokio runtime: {}", e);
            return 2;
        }
    };
    let outcome = runtime.block_on(async {
        let fixture = ProbeServer::start().context("starting the W763A fixture server")?;
        ensure_port_free(cfg.port)?;
        let fp = if cfg.fp_gate {
            Some(crate::verify_fp::run_fp_gate(cfg.fp_config(), &bin, cfg.port, &fixture).await?)
        } else {
            None
        };
        ensure_port_free(cfg.port)?;
        let frame = if cfg.frame_gate {
            Some(
                crate::verify_frame::run_frame_gate(cfg.frame_config(), &bin, cfg.port, &fixture)
                    .await?,
            )
        } else {
            None
        };
        Ok::<(Option<FpGateReport>, Option<FrameGateReport>), anyhow::Error>((fp, frame))
    });
    let (fp, frame) = match outcome {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[gates] setup error: {:#}", e);
            return 2;
        }
    };
    if let Some(rep) = &fp {
        print!("{}", render_fp_section(rep));
    }
    if let Some(rep) = &frame {
        print!("{}", render_frame_section(rep));
    }
    let mut failures: Vec<String> = Vec::new();
    if let Some(rep) = &fp {
        failures.extend(rep.failures());
    }
    if let Some(rep) = &frame {
        failures.extend(rep.failures());
    }
    let pass = failures.is_empty()
        && (fp.is_some() || frame.is_some())
        && fp.as_ref().map(|r| r.pass()).unwrap_or(true)
        && frame.as_ref().map(|r| r.pass()).unwrap_or(true);
    println!("\nVERDICT: {}", if pass { "PASS" } else { "FAIL" });
    for f in &failures {
        println!("  failure: {}", f);
    }
    if let Some(target) = cfg.json_out.as_ref() {
        let doc = json!({
            "wave": crate::verify_fp::FP_WAVE,
            "profile": cfg.profile,
            "port": cfg.port,
            "engine": {
                "path": engine.path,
                "size_bytes": engine.size_bytes,
                "sha256": engine.sha256,
                "source_commit": engine.source_commit,
            },
            "fingerprint": fp.as_ref().map(fp_json),
            "frame_realms": frame.as_ref().map(frame_json),
            "failures": failures,
            "pass": pass,
        });
        let pretty = serde_json::to_string_pretty(&doc).unwrap_or_default();
        if target == "-" {
            println!("{}", pretty);
        } else {
            match std::fs::write(target, &pretty) {
                Ok(()) => println!("\n[gates] JSON report: {}", target),
                Err(e) => eprintln!("[gates] could not write {}: {}", target, e),
            }
        }
    }
    if pass {
        0
    } else {
        1
    }
}

/// `kyvelix-gate-runner verify …` entry point: parse, run, print/write, and
/// return the process exit code (0 PASS / 1 FAIL / 2 setup error).
pub fn verify_main(args: &[String]) -> i32 {
    let cfg = match parse_verify_args(args) {
        Ok(Some(cfg)) => cfg,
        Ok(None) => return 0,
        Err(e) => {
            eprintln!("[verify] argument error: {}\n{}", e, VERIFY_USAGE);
            return 2;
        }
    };
    let json_target = cfg
        .json_out
        .clone()
        .unwrap_or_else(|| "kyvelix-verify.json".to_string());
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[verify] failed to build the tokio runtime: {}", e);
            return 2;
        }
    };
    let report = match runtime.block_on(run_verify(cfg)) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[verify] setup error: {:#}", e);
            return 2;
        }
    };
    let json = verify_json(&report);
    let pretty = serde_json::to_string_pretty(&json).unwrap_or_default();
    if json_target == "-" {
        println!("{}", pretty);
    } else {
        print!("{}", render_verify_table(&report));
        match std::fs::write(&json_target, &pretty) {
            Ok(()) => println!("\n[verify] JSON report: {}", json_target),
            Err(e) => eprintln!("[verify] could not write {}: {}", json_target, e),
        }
    }
    if report.pass() {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- readyTimeouts semantics ----------------------------------------

    /// W740A's bug: a script-bearing page answers `ready:false` on every
    /// cycle. That is 200 READY POLLS and ZERO timeouts — never 200 failures.
    #[test]
    fn answered_not_ready_is_a_poll_not_a_timeout() {
        let mut c = CycleCounters::default();
        for _ in 0..200 {
            c.begin_cycle();
            c.observe_ready(ReadyObservation::AnsweredNotReady);
            c.observe_extract(Ok(Some("some text")));
        }
        assert_eq!(c.cycles, 200);
        assert_eq!(c.ready_polls, 200);
        assert_eq!(c.ready_timeout, 0);
        assert_eq!(c.nav_failures, 0);
        assert_eq!(c.extract_empty, 0);
        assert!(c.healthy());
        let j = c.to_json();
        assert_eq!(j["ready_polls"], json!(200));
        assert_eq!(j["ready_timeout"], json!(0));
    }

    /// Only an unanswered barrier counts as a timeout.
    #[test]
    fn unanswered_barrier_is_the_only_timeout() {
        let mut c = CycleCounters::default();
        c.begin_cycle();
        c.observe_ready(ReadyObservation::Ready);
        c.begin_cycle();
        c.observe_ready(ReadyObservation::Timeout);
        assert_eq!(c.ready_polls, 2);
        assert_eq!(c.ready_timeout, 1);
        assert!(!c.healthy());
    }

    /// Nav failures, extract failures and empty extraction are distinct.
    #[test]
    fn failure_counters_do_not_bleed() {
        let mut c = CycleCounters::default();
        c.begin_cycle();
        c.nav_failures += 1;
        c.observe_extract(Err(()));
        c.begin_cycle();
        c.observe_ready(ReadyObservation::AnsweredNotReady);
        c.observe_extract(Ok(Some("   ")));
        c.begin_cycle();
        c.observe_ready(ReadyObservation::AnsweredNotReady);
        c.observe_extract(Ok(None));
        assert_eq!(c.cycles, 3);
        assert_eq!(c.nav_failures, 1);
        assert_eq!(c.extract_failures, 1);
        assert_eq!(c.extract_empty, 2);
        assert_eq!(c.ready_timeout, 0);
        // Empty extraction is reportable but is NOT a health failure.
        let mut only_empty = CycleCounters::default();
        only_empty.begin_cycle();
        only_empty.observe_ready(ReadyObservation::AnsweredNotReady);
        only_empty.observe_extract(Ok(Some("")));
        assert_eq!(only_empty.extract_empty, 1);
        assert!(only_empty.healthy());
        assert!(!c.healthy());
    }

    // ---- retention math --------------------------------------------------

    #[test]
    fn per_block_deltas_use_the_baseline() {
        // baseline 100 KiB; blocks of 2: [+100, +200, -50, +100] KiB.
        let series = [200u64, 300, 500, 450, 550];
        let d = per_block_deltas_mb(&series, 100, 2);
        assert_eq!(d.len(), 3);
        assert!((d[0] - 200.0 / 1024.0).abs() < 1e-9);
        assert!((d[1] - 150.0 / 1024.0).abs() < 1e-9);
        assert!((d[2] - 100.0 / 1024.0).abs() < 1e-9);
        assert!(per_block_deltas_mb(&series, 100, 0).is_empty());
    }

    #[test]
    fn slope_of_a_linear_series_is_exact() {
        // +1 MiB per cycle for 100 cycles.
        let series: Vec<u64> = (0..100).map(|i| 10 * 1024 + i * 1024).collect();
        let s = slope_mb_per_cycle(&series);
        assert!((s - 1.0).abs() < 1e-9, "slope {}", s);
        assert_eq!(slope_mb_per_cycle(&[5]), 0.0);
        assert_eq!(slope_mb_per_cycle(&[]), 0.0);
    }

    /// A flat tail (W740A QJS shape) classifies as PLATEAU.
    #[test]
    fn flat_tail_is_a_plateau() {
        // warm-up ramp for 40 cycles then flat at 40 MB.
        let mut kb: Vec<u64> = (0..40).map(|i| 31 * 1024 + i * 200).collect();
        kb.extend(std::iter::repeat(40 * 1024).take(160));
        let v = evaluate_retention(&kb, 10 * 1024, &RetentionThresholds::default(), true);
        assert_eq!(v.class, RetentionClass::Plateau, "{:?}", v);
        assert!(v.pass);
        assert!(v.last_block_delta_mb.unwrap().abs() < 1.0);
    }

    /// A continuing leak is a SLOPE and fails even a bounded arm.
    #[test]
    fn linear_growth_is_a_slope() {
        let kb: Vec<u64> = (0..200).map(|i| 31 * 1024 + i * 1024).collect();
        let v = evaluate_retention(&kb, 10 * 1024, &RetentionThresholds::default(), false);
        assert_eq!(v.class, RetentionClass::Slope, "{:?}", v);
        assert!(!v.pass);
        assert!((v.all_slope_mb - 1.0).abs() < 1e-9);
    }

    /// JSC's profile: big floor jump, then slow creep inside a band.
    #[test]
    fn bounded_floor_with_creep_is_bounded() {
        let mut kb: Vec<u64> = vec![386 * 1024];
        // 200 cycles: +2 MB/cycle to a 600 MB floor, then 0.3 MB/cycle creep.
        let mut v = 386u64 * 1024;
        for _ in 0..100 {
            v += 2 * 1024;
            kb.push(v);
        }
        for _ in 0..100 {
            v += 300;
            kb.push(v);
        }
        let verdict = evaluate_retention(&kb, 10 * 1024, &RetentionThresholds::default(), false);
        assert_eq!(verdict.class, RetentionClass::Bounded, "{:?}", verdict);
        assert!(verdict.pass);
        // ...but the QuickJS arm demands a plateau.
        let strict = evaluate_retention(&kb, 10 * 1024, &RetentionThresholds::default(), true);
        assert!(!strict.pass);
    }

    #[test]
    fn short_series_is_flagged_as_unobservable() {
        let kb: Vec<u64> = (0..25).map(|_| 40 * 1024).collect();
        let v = evaluate_retention(&kb, 39 * 1024, &RetentionThresholds::default(), true);
        assert!(v
            .reasons
            .iter()
            .any(|r| r.contains("asymptote is not observable")));
    }

    // ---- TTE statistics --------------------------------------------------

    fn run(site: &str, engine: &str, tte: f64) -> TteRun {
        TteRun {
            site: site.to_string(),
            url: format!("https://{}/", site),
            target: format!("T-{}", tte),
            engine: engine.to_string(),
            decision: String::new(),
            tte_ms: tte,
            timed_out: false,
            blocked: false,
            block_reason: None,
            text_len: Some(100),
            polls: 3,
            nav_failure: false,
        }
    }

    #[test]
    fn timed_out_runs_are_excluded_from_median() {
        let mut runs = vec![
            run("example.com", "quickjs", 40.0),
            run("example.com", "quickjs", 60.0),
            run("example.com", "quickjs", 50.0),
        ];
        let mut censored = run("example.com", "quickjs", 30_000.0);
        censored.timed_out = true;
        runs.push(censored);
        let stats = tte_stats("example.com", &runs);
        assert_eq!(stats.runs, 4);
        assert_eq!(stats.n_in, 3);
        assert_eq!(stats.n_excluded_timeout, 1);
        assert_eq!(stats.med_ms, Some(50.0));
        assert!(!stats.censored);
    }

    #[test]
    fn all_runs_timed_out_is_censored_not_zero() {
        let mut a = run("bbc", "jsc", 30_000.0);
        a.timed_out = true;
        let mut b = run("bbc", "jsc", 30_000.0);
        b.timed_out = true;
        let stats = tte_stats("bbc", &[a, b]);
        assert_eq!(stats.n_in, 0);
        assert_eq!(stats.med_ms, None);
        assert_eq!(stats.p95_ms, None);
        assert!(stats.censored);
    }

    #[test]
    fn blocked_and_nav_failed_runs_are_excluded() {
        let mut blocked = run("usa.gov", "jsc", 900.0);
        blocked.blocked = true;
        blocked.block_reason = Some("challenge-dom".to_string());
        let mut nav = run("usa.gov", "jsc", 1.0);
        nav.nav_failure = true;
        let runs = vec![run("usa.gov", "jsc", 7000.0), blocked, nav];
        let stats = tte_stats("usa.gov", &runs);
        assert_eq!(stats.n_in, 1);
        assert_eq!(stats.n_excluded_blocked, 1);
        assert_eq!(stats.n_excluded_nav, 1);
        assert_eq!(stats.med_ms, Some(7000.0));
    }

    #[test]
    fn overall_tte_mixes_sites_and_skips_censored() {
        let mut to = run("bbc", "jsc", 30_000.0);
        to.timed_out = true;
        let runs = vec![
            run("example.com", "quickjs", 40.0),
            run("example.com", "quickjs", 60.0),
            to,
        ];
        let (med, p95, n) = tte_overall(&runs);
        assert_eq!(n, 2);
        assert_eq!(med, Some(50.0));
        assert!(p95.unwrap() >= 50.0 && p95.unwrap() <= 60.0);
        assert_eq!(tte_overall(&[]), (None, None, 0));
    }

    #[test]
    fn includable_requires_clean_runs() {
        assert!(run("a", "quickjs", 1.0).includable());
        let mut r = run("a", "quickjs", 1.0);
        r.timed_out = true;
        assert!(!r.includable());
        r.timed_out = false;
        r.blocked = true;
        assert!(!r.includable());
        r.blocked = false;
        r.nav_failure = true;
        assert!(!r.includable());
    }

    // ---- soak + startup --------------------------------------------------

    #[test]
    fn marginal_per_tab_matches_the_soak_formula() {
        // baseline 10 MiB, then +6 MiB, +6 MiB, +6 MiB.
        let base = 10 * 1024u64;
        let series = [16 * 1024u64, 22 * 1024, 28 * 1024];
        let (marginal, per) = marginal_per_tab(base, &series);
        assert!((marginal - 18.0).abs() < 1e-9, "marginal {}", marginal);
        assert!((per - 6.0).abs() < 1e-9, "per {}", per);
        // A GC reclaim lowers RSS: the delta saturates at 0 (never wraps) and
        // the reclaim is NOT credited back, so the sum counts only the climbs:
        // (+6) + (0) + (+8) = 14 MB — the same formula `kyvelix-soak` prints.
        let reclaimed = [16 * 1024u64, 12 * 1024, 20 * 1024];
        let (m, _) = marginal_per_tab(base, &reclaimed);
        assert!((m - 14.0).abs() < 1e-9, "marginal {}", m);
        assert_eq!(marginal_per_tab(base, &[]), (0.0, 0.0));
    }

    #[test]
    fn startup_summary_reports_min_med_max() {
        let s = startup_summary(&[5.0, 1.0, 3.0, 2.0, 4.0]);
        assert_eq!(s.n, 5);
        assert!((s.min_ms - 1.0).abs() < 1e-9);
        assert!((s.med_ms - 3.0).abs() < 1e-9);
        assert!((s.max_ms - 5.0).abs() < 1e-9);
        assert_eq!(startup_summary(&[]).n, 0);
    }

    // ---- engine log parsing ---------------------------------------------

    #[test]
    fn decisions_keep_the_last_line_per_target() {
        let log = "\
[boot] start
[backend] target=T1 url=https://example.com/ backend=quickjs reason=Default stale=false
[W728A] heavy-js hint target=T2 url=https://usa.gov/ backend=jsc reason=HeavyJs scripts=30 script_bytes=300000 inline=1 module=false spa_shell=false engine+persona=jsc+Chrome131Win11
[backend] target=T2 url=https://usa.gov/ backend=quickjs reason=Default stale=false
[backend] target=T2 url=https://usa.gov/ backend=jsc reason=HeavyJs stale=true
";
        let d = parse_decisions(log);
        assert_eq!(d.get("T1").map(|s| s.as_str()), Some("quickjs"));
        assert_eq!(d.get("T2").map(|s| s.as_str()), Some("jsc"));
    }

    #[test]
    fn unrelated_log_lines_are_ignored() {
        let d = parse_decisions("[net] backend=cache target=ignore-me\n[perf] commit target=T9\n");
        assert!(d.is_empty());
    }

    #[test]
    fn identity_prefers_the_stack_probe_then_the_log() {
        assert_eq!(
            run_engine_identity("jsc", "quickjs"),
            ("jsc".to_string(), "stack-probe")
        );
        assert_eq!(
            run_engine_identity("unknown", "quickjs"),
            ("quickjs".to_string(), "selector-log")
        );
        assert_eq!(
            run_engine_identity("unknown", ""),
            ("unknown".to_string(), "none")
        );
        assert_eq!(
            run_engine_identity("unknown", "auto"),
            ("unknown".to_string(), "none")
        );
    }

    // ---- site matrix + args ---------------------------------------------

    #[test]
    fn auto_site_lookup_accepts_name_and_url_fragment() {
        assert_eq!(auto_site("example.com").unwrap().expect, EngineExpect::QuickJs);
        assert_eq!(auto_site("news.ycombinator.com").unwrap().expect, EngineExpect::QuickJs);
        assert_eq!(auto_site("wikipedia.org").unwrap().expect, EngineExpect::QuickJs);
        assert_eq!(auto_site("usa.gov").unwrap().expect, EngineExpect::Jsc);
        assert_eq!(auto_site("react.dev").unwrap().expect, EngineExpect::Jsc);
        assert_eq!(auto_site("aliexpress").unwrap().expect, EngineExpect::Jsc);
        assert_eq!(auto_site("bbc").unwrap().expect, EngineExpect::Jsc);
        assert!(auto_site("nope.example").is_none());
    }

    #[test]
    fn light_sites_allow_the_title_heavy_sites_require_rendered_text() {
        for s in AUTO_SITES {
            match s.expect {
                EngineExpect::QuickJs => assert_eq!(
                    s.predicate,
                    SitePredicate::TitleOrText,
                    "{} must use title-or-text",
                    s.name
                ),
                EngineExpect::Jsc => assert_eq!(
                    s.predicate,
                    SitePredicate::TextOnly,
                    "{} must require rendered text",
                    s.name
                ),
            }
        }
        assert!(SitePredicate::TitleOrText.include_title());
        assert!(!SitePredicate::TextOnly.include_title());
    }

    #[test]
    fn matrix_covers_both_engines() {
        let qjs = AUTO_SITES.iter().filter(|s| s.expect == EngineExpect::QuickJs).count();
        let jsc = AUTO_SITES.iter().filter(|s| s.expect == EngineExpect::Jsc).count();
        assert_eq!(qjs, 3);
        assert_eq!(jsc, 4);
        assert!(AUTO_SITES.iter().all(|s| !s.marker.is_empty()));
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_defaults_and_smoke_profile() {
        let cfg = parse_verify_args(&args(&["--artifact", "/tmp/art", "--quiet"]))
            .unwrap()
            .unwrap();
        assert_eq!(cfg.cycles, DEFAULT_RETENTION_CYCLES);
        assert_eq!(cfg.tte_runs, DEFAULT_TTE_RUNS);
        assert_eq!(cfg.tabs, DEFAULT_SOAK_TABS);
        assert_eq!(cfg.startup_runs, DEFAULT_STARTUP_RUNS);
        assert_eq!(cfg.sites.len(), AUTO_SITES.len());
        assert!(cfg.overrides);
        assert_eq!(
            cfg.artifact_dir.as_deref(),
            Some(Path::new("/tmp/art"))
        );
        let smoke = parse_verify_args(&args(&["--profile", "smoke", "--artifact", "/tmp/art"]))
            .unwrap()
            .unwrap();
        assert_eq!(smoke.profile, "smoke");
        assert_eq!(smoke.cycles, 20);
        assert_eq!(smoke.tte_runs, 1);
        assert_eq!(smoke.tabs, 10);
        assert_eq!(smoke.sites.len(), 4);
        assert!(smoke.sites.iter().all(|s| s.name != "bbc"));
    }

    #[test]
    fn parse_sites_subset_and_json_stdout() {
        let cfg = parse_verify_args(&args(&["--sites", "example.com,usa.gov", "--json", "-"]))
            .unwrap()
            .unwrap();
        assert_eq!(cfg.sites.len(), 2);
        assert_eq!(cfg.json_out.as_deref(), Some("-"));
    }

    #[test]
    fn parse_rejects_bad_input() {
        assert!(parse_verify_args(&args(&["--sites", "nope"])).is_err());
        assert!(parse_verify_args(&args(&["--cycles", "x"])).is_err());
        assert!(parse_verify_args(&args(&["--bogus"])).is_err());
        assert!(parse_verify_args(&args(&["--artifact"])).is_err());
    }

    /// W763A: the two regression gates are on by default and configurable.
    #[test]
    fn parse_fingerprint_and_frame_gate_flags() {
        let cfg = parse_verify_args(&args(&["--artifact", "/tmp/art"]))
            .unwrap()
            .unwrap();
        assert!(cfg.fp_gate && cfg.frame_gate);
        assert_eq!(cfg.fp_engines, vec!["quickjs".to_string(), "jsc".to_string()]);
        assert_eq!(cfg.fp_personas.len(), DEFAULT_FP_PERSONAS.len());
        assert_eq!(cfg.frame_iframes, DEFAULT_FRAME_IFRAMES);
        assert_eq!(cfg.frame_reps, DEFAULT_FRAME_REPS);
        assert_eq!(cfg.frame_engine, DEFAULT_FRAME_ENGINE);
        assert!(cfg.frame_cache_off);

        let off = parse_verify_args(&args(&[
            "--no-fp-gate",
            "--no-frame-gate",
            "--no-frame-cache-off",
        ]))
        .unwrap()
        .unwrap();
        assert!(!off.fp_gate && !off.frame_gate && !off.frame_cache_off);

        let tuned = parse_verify_args(&args(&[
            "--fp-personas",
            "chrome131-win11,firefox-linux",
            "--fp-engines",
            "quickjs",
            "--frame-iframes",
            "5",
            "--frame-reps",
            "1",
            "--frame-engine",
            "jsc",
            "--frame-budget-ms",
            "1200",
            "--frame-per-realm-ms",
            "240",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(tuned.fp_personas.len(), 2);
        assert_eq!(tuned.fp_engines, vec!["quickjs".to_string()]);
        assert_eq!(tuned.frame_iframes, 5);
        assert_eq!(tuned.frame_reps, 1);
        assert_eq!(tuned.frame_engine, "jsc");
        // 1200 ms quoted at 20 frames scales to 300 ms for 5 frames.
        assert!((tuned.frame_config().budget_ms() - 300.0).abs() < 1e-9);
        assert!((tuned.frame_per_realm_budget_ms - 240.0).abs() < 1e-9);
        assert_eq!(tuned.fp_config().worlds, DEFAULT_FP_WORLDS);
    }

    /// The smoke profile halves the frame gate but argument order never flips a
    /// gate the reviewer turned off.
    #[test]
    fn smoke_profile_and_gate_flags_are_order_independent() {
        let smoke = parse_verify_args(&args(&["--profile", "smoke"])).unwrap().unwrap();
        assert_eq!(smoke.frame_iframes, SMOKE_FRAME_IFRAMES);
        assert_eq!(smoke.frame_reps, SMOKE_FRAME_REPS);
        assert!(!smoke.frame_cache_off);
        assert_eq!(smoke.fp_personas.len(), SMOKE_FP_PERSONAS.len());
        assert!(smoke.fp_gate && smoke.frame_gate);

        let before = parse_verify_args(&args(&["--no-frame-gate", "--profile", "smoke"]))
            .unwrap()
            .unwrap();
        assert!(!before.frame_gate);
        let after = parse_verify_args(&args(&["--profile", "smoke", "--no-frame-gate"]))
            .unwrap()
            .unwrap();
        assert!(!after.frame_gate);
    }

    #[test]
    fn help_returns_none() {
        assert!(parse_verify_args(&args(&["--help"])).unwrap().is_none());
    }

    /// The report passes only when every check passes.
    #[test]
    fn report_verdict_requires_every_check() {
        let mut rep = VerifyReport {
            engine: EngineMeta {
                path: "x".into(),
                size_bytes: 1,
                sha256: "0123456789abcdef".into(),
                source_commit: None,
                source: "test".into(),
            },
            profile: "smoke".into(),
            port: 1,
            startup_version: StartupSummary::default(),
            startup_cdp: StartupSummary::default(),
            startup_samples: Vec::new(),
            fp: None,
            frame: None,
            runs: Vec::new(),
            site_stats: Vec::new(),
            auto: Vec::new(),
            overrides: Vec::new(),
            retention: RetentionArm {
                engine: "quickjs".into(),
                site: RETENTION_SITE.into(),
                cycles: 200,
                baseline_mb: 31.0,
                end_mb: 39.0,
                end_hwm_mb: 46.0,
                rss_kb: Vec::new(),
                per_100_delta_mb: vec![5.9, 2.2],
                verdict: RetentionVerdict {
                    class: RetentionClass::Plateau,
                    tail_slope_mb: 0.01,
                    all_slope_mb: 0.04,
                    last_block_delta_mb: Some(2.2),
                    first_block_delta_mb: Some(5.9),
                    ceiling_mb: 46.0,
                    pass: true,
                    reasons: Vec::new(),
                },
                counters: CycleCounters::default(),
            },
            soak: SoakArm {
                engine: "quickjs".into(),
                tabs: 100,
                baseline_mb: 10.0,
                high_water_mb: 640.0,
                marginal_mb: 624.0,
                mb_per_tab: 6.24,
                nav_failures: 0,
                budget_mb: 2048.0,
                pass: true,
            },
            checks: vec![check("startup", true, "ok".into())],
            failures: Vec::new(),
        };
        assert!(rep.pass());
        rep.checks.push(check("soak", false, "bad".into()));
        assert!(!rep.pass());
        rep.checks.clear();
        rep.checks.push(check("startup", true, "ok".into()));
        rep.failures.push("boom".into());
        assert!(!rep.pass());
    }
}
