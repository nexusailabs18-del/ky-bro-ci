//! WPT (Web Platform Tests) runner for KYVELIX.
//!
//! Runs WPT test subsets against the engine via CDP. Includes an expectations
//! database (known-fail list) so the runner exits non-zero only on regressions
//! vs baseline.

use std::collections::HashMap;
use std::fs;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::time::timeout;
use tungstenite::protocol::Message;
use tungstenite::client::IntoClientRequest;
use futures::{SinkExt, StreamExt};

use crate::engine_resolve;
use crate::engine_resolve::{engine_exec_command, engine_vlimit_kb};
use crate::port_guard;
use crate::wpt_server::{fixture_resolves, WptServer, WPT_SERVER_PORT};

const CDP_PORT: u16 = 9443;

/// CDP port for the spawned engine, overridable via KYVELIX_WPT_CDP_PORT so
/// concurrent runner processes do not collide on the fixed port.
fn cdp_port() -> u16 {
    std::env::var("KYVELIX_WPT_CDP_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(CDP_PORT)
}
const STARTUP_TIMEOUT_MS: u64 = 10_000;
const TEST_TIMEOUT_MS: u64 = 30_000;
/// KYVELIX-W623A: WPT `<meta name=timeout content=...>` per-test budgets.
///
/// WPT grants a test a longer (or shorter) budget than the runner default via
/// `<meta name=timeout content=long|short|default>`: spec `long` = 60 s,
/// `short` = 10 s, `default`/absent = 30 s. The runner used a flat
/// [`TEST_TIMEOUT_MS`] (30 s) for the DOMContentLoaded wait, so a legitimate
/// `long` test whose DCL lands at 36–38 s was reported as
/// "domContentEventFired not received" — e.g.
/// `dom/nodes/Document-characterSet-normalization-1/-2.html`, whose ~105
/// iframes each bootstrap a fresh JS realm (per-frame realm creation is the
/// dominant cost).
///
/// WKA37/WKA34 showed that 60 s is still a **budget artifact**, not a
/// semantic gate, for that fixture: the same file measured 43–45 s (Pass) and
/// 168.6 s (Fail) on the same host depending on load, and both variants
/// legitimately need 120–145 s of frame-realm bootstrap. The reported symptom
/// was `testharness results not found`, i.e. the harness killed the page
/// before it could publish `__kyvelix_results`, which then scored as a
/// regression or a flake by host load alone.
///
/// So the runner default for the `long` tier is **300 s** (above the
/// known-slow fixtures) and it is configurable in three ways, highest
/// precedence first: `--timeout-long-ms N` / `--timeout-ms N` flags,
/// `WPT_TIMEOUT_LONG_MS` / `WPT_TIMEOUT_DEFAULT_MS` env, then this default.
/// `WPT_TIMEOUT_LONG_MS=60000` restores the literal WPT spec budget. Whatever
/// is in effect is printed in the run summary.
pub const META_TIMEOUT_LONG_MS: u64 = 300_000;
const META_TIMEOUT_SHORT_MS: u64 = 10_000;

/// WKA37: the exact fixture the `long` default exists for, so the report and
/// the docs can name it instead of describing it.
pub const KNOWN_SLOW_LONG_FIXTURES: &[&str] = &[
    "dom/nodes/Document-characterSet-normalization-1.html",
    "dom/nodes/Document-characterSet-normalization-2.html",
];

/// WPT `<meta name=timeout content=...>` tiers.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum WptTimeoutKind {
    /// `<meta name=timeout content=long>` (spec 60 s, runner default 300 s).
    Long,
    /// `<meta name=timeout content=short>` (spec 10 s).
    Short,
    /// No meta, or `content=default` (spec 30 s).
    Default,
}

/// Map a `content=` value to a timeout tier (case-insensitive, trimmed).
fn parse_timeout_kind(value: &str) -> Option<WptTimeoutKind> {
    match value.trim().to_ascii_lowercase().as_str() {
        "long" => Some(WptTimeoutKind::Long),
        "short" => Some(WptTimeoutKind::Short),
        "default" => Some(WptTimeoutKind::Default),
        _ => None,
    }
}

/// Default (un-overridden) budget for a tier, in ms.
fn timeout_kind_default_ms(kind: WptTimeoutKind) -> u64 {
    match kind {
        WptTimeoutKind::Long => META_TIMEOUT_LONG_MS,
        WptTimeoutKind::Short => META_TIMEOUT_SHORT_MS,
        WptTimeoutKind::Default => TEST_TIMEOUT_MS,
    }
}

/// KYVELIX-WKA43: the three per-test budgets actually in effect for a run,
/// resolved once (flag > env > default) so the summary can report them and so
/// a slow-but-correct fixture is not scored as a failure by an accident of
/// host load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WptTimeouts {
    /// Tier for tests with no `<meta name=timeout>` (or `content=default`).
    pub default_ms: u64,
    /// Tier for `<meta name=timeout content=long>` — the tier the
    /// `characterSet-normalization` fixtures use.
    pub long_ms: u64,
    /// Tier for `<meta name=timeout content=short>`.
    pub short_ms: u64,
}

impl Default for WptTimeouts {
    fn default() -> Self {
        // One source of truth for the per-tier defaults.
        Self {
            default_ms: timeout_kind_default_ms(WptTimeoutKind::Default),
            long_ms: timeout_kind_default_ms(WptTimeoutKind::Long),
            short_ms: timeout_kind_default_ms(WptTimeoutKind::Short),
        }
    }
}

/// Env var for one tier's budget, if it has one.
fn timeout_env_var(kind: WptTimeoutKind) -> &'static str {
    match kind {
        WptTimeoutKind::Long => "WPT_TIMEOUT_LONG_MS",
        WptTimeoutKind::Short => "WPT_TIMEOUT_SHORT_MS",
        WptTimeoutKind::Default => "WPT_TIMEOUT_DEFAULT_MS",
    }
}

fn env_ms(kind: WptTimeoutKind) -> Option<u64> {
    std::env::var(timeout_env_var(kind))
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
}

impl WptTimeouts {
    /// Resolve from `env` only (the historical path, used when no flag is
    /// given). Kept separate so tests can drive the env tier without touching
    /// the process environment.
    pub fn from_env() -> Self {
        let base = Self::default();
        Self {
            default_ms: env_ms(WptTimeoutKind::Default).unwrap_or(base.default_ms),
            long_ms: env_ms(WptTimeoutKind::Long).unwrap_or(base.long_ms),
            short_ms: env_ms(WptTimeoutKind::Short).unwrap_or(base.short_ms),
        }
    }

    /// Resolve with explicit flag overrides applied last (flag wins).
    pub fn with_overrides(mut self, default_ms: Option<u64>, long_ms: Option<u64>) -> Self {
        if let Some(ms) = default_ms {
            self.default_ms = ms;
        }
        if let Some(ms) = long_ms {
            self.long_ms = ms;
        }
        self
    }

    /// Budget for one declared tier.
    pub fn for_kind(&self, kind: WptTimeoutKind) -> u64 {
        match kind {
            WptTimeoutKind::Long => self.long_ms,
            WptTimeoutKind::Short => self.short_ms,
            WptTimeoutKind::Default => self.default_ms,
        }
    }

    /// One-line report row for the run summary.
    pub fn summary(&self) -> String {
        format!(
            "per-test budgets: default {} ms | long {} ms | short {} ms (flags --timeout-ms/--timeout-long-ms, env {} / {} / {})",
            self.default_ms,
            self.long_ms,
            self.short_ms,
            timeout_env_var(WptTimeoutKind::Default),
            timeout_env_var(WptTimeoutKind::Long),
            timeout_env_var(WptTimeoutKind::Short),
        )
    }
}

/// Resolve a tier to ms for a run, honouring the resolved [`WptTimeouts`].
fn resolved_timeout_ms(kind: WptTimeoutKind, timeouts: &WptTimeouts) -> u64 {
    timeouts.for_kind(kind)
}

/// Scan an HTML document for `<meta name=timeout content=long|short|default>`
/// and return the declared tier. Tolerates attribute order, single/double/
/// unquoted values, and arbitrary whitespace/case (via [`extract_meta_attr`]).
/// Returns `None` when no recognised timeout meta is present.
fn parse_meta_timeout_kind(html: &str) -> Option<WptTimeoutKind> {
    // ASCII-lowercase preserves byte length (only A–Z change), so every offset
    // computed against `lower` stays valid when slicing it — no char-boundary
    // panic on non-ASCII documents.
    let lower = html.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find("<meta") {
        let tag_start = search_from + rel;
        let after = tag_start + "<meta".len();
        // Tag-name boundary: `<metadata` (SVG) must not match.
        let is_tag = lower[after..]
            .chars()
            .next()
            .map_or(true, |c| c.is_whitespace() || c == '/' || c == '>');
        if !is_tag {
            search_from = after;
            continue;
        }
        let tag = match lower[tag_start..].find('>') {
            Some(e) => &lower[tag_start..=tag_start + e],
            None => &lower[tag_start..],
        };
        let name = extract_meta_attr(tag, "name").unwrap_or_default();
        if name.trim().eq_ignore_ascii_case("timeout") {
            if let Some(value) = extract_meta_attr(tag, "content") {
                if let Some(kind) = parse_timeout_kind(&value) {
                    return Some(kind);
                }
            }
        }
        search_from = tag_start + tag.len();
    }
    None
}
/// Base harness-poll budget: how long a page that yields to the event loop
/// may take to finish after DCL. Unchanged for the common case.
const HARNESS_POLL_TIMEOUT_MS: u64 = 45_000;
/// KYVELIX-W200A: leash on a SINGLE harness poll.
///
/// A page that runs its subtests synchronously — `url/failure.html`
/// registers and executes ~1175 subtests in one uninterrupted burst and
/// completes at ~160 s — cannot answer ANY `Runtime.evaluate` until the
/// burst ends, because the poll queues behind the page's own execution on
/// the engine's JS lane. The old flat 60 s read cap aborted such a page
/// mid-run ("Runtime.evaluate poll failed") even though it completes
/// correctly. This leash bounds how long ONE poll may wait for the engine
/// to answer: deliberately generous (the longest measured legitimate
/// synchronous burst is ~160 s) yet still bounded, so a wedged page fails
/// — later, and with a message that says why.
const HARNESS_POLL_LEASH_MS: u64 = 300_000;
/// KYVELIX-W200A: budget granted per registered-but-unfinished subtest.
/// Measured on `url/failure.html`: 1175 subtests complete in ~150 s of
/// synchronous execution ≈ 128 ms/subtest, so 150 ms covers the
/// synchronous case with headroom.
const HARNESS_PER_SUBTEST_MS: u64 = 150;
/// KYVELIX-W200A: hard ceiling on the adaptive budget, measured from the
/// first poll. No page may hold the runner longer than this, however many
/// subtests it declares.
const HARNESS_MAX_BUDGET_MS: u64 = 600_000;
/// Environment variable overriding [`HARNESS_POLL_LEASH_MS`], in ms.
const HARNESS_LEASH_ENV_VAR: &str = "WPT_HARNESS_LEASH_MS";
const HARNESS_POLL_INTERVAL_MS: u64 = 200;
/// KYVELIX-W200A: a harness-poll read longer than this means the page held
/// the engine's JS lane (a synchronous subtest burst) rather than idling —
/// the response was delayed by page work, so that time is progress and must
/// restart the poll window instead of consuming it. A prompt poll answers in
/// milliseconds; 5 s separates the two cases with a wide margin.
const HARNESS_BUSY_READ_MS: u64 = 5_000;
/// Hard cap on any single CDP WebSocket read — a missing reply must
/// fail the test, never hang the runner.
const READ_TIMEOUT_MS: u64 = 10_000;

/// KYVELIX-W200A: outer harness-poll budget (ms) for a snapshot reporting
/// `pending` registered-but-unfinished subtests.
///
/// A page that registers its subtests up front and executes them in one
/// synchronous burst (`url/failure.html`: ~1191 subtests, ~160 s) cannot
/// answer any poll until the burst ends, so the flat 45 s window expired
/// long before completion. Scale by pending count (150 ms/subtest,
/// measured), keep the 45 s base for prompt pages, clamp to the hard cap.
/// The budget only ever grows across polls (the caller max-es it in), so a
/// page that registers more work mid-run stays covered.
fn harness_poll_budget_ms(pending: u64) -> u64 {
    if pending == 0 {
        return HARNESS_POLL_TIMEOUT_MS;
    }
    pending
        .saturating_mul(HARNESS_PER_SUBTEST_MS)
        .max(HARNESS_POLL_TIMEOUT_MS)
        .min(HARNESS_MAX_BUDGET_MS)
}

/// KYVELIX-W200A: true when a harness-poll read that took `read_ms` should
/// restart the poll window.
///
/// A read longer than [`HARNESS_BUSY_READ_MS`] means the page held the
/// engine's JS lane — the evaluate queued behind the page's own synchronous
/// work (a subtest burst) — so the elapsed time is page progress, not idle
/// waiting, and the window restarts from the response. A prompt read (the
/// page is idle but still working) leaves the window running, so a page
/// that answers every poll yet never completes still fails at its budget.
fn harness_window_restarts(read_ms: u64) -> bool {
    read_ms > HARNESS_BUSY_READ_MS
}

// KYVELIX-W189A: the engine address-space cap (`DEFAULT_ENGINE_VLIMIT_KB`,
// `engine_vlimit_kb`, `engine_vlimit_prefix`) now lives in
// `crate::engine_resolve` and is imported above, so this runner and the
// `.dat` corpus runner share ONE resolution. W187A raised this default from
// 1 GiB to 4 GiB (W184A measured ~6.8 MB of address space per live frame
// realm, so a ~105-iframe page legitimately needs ~1.06 GB and the old cap
// killed the engine mid-test) — but `wpt_dat.rs` still hardcoded
// `ulimit -v 1048576`, so the `.dat` runner silently kept the old 1 GiB cap
// and ignored `WPT_ENGINE_VLIMIT_KB` entirely. The rationale for the value is
// documented on `engine_resolve::DEFAULT_ENGINE_VLIMIT_KB`; the unit tests
// pinning it live in both modules.

/// WPT test result
#[derive(Debug, Clone, Serialize, Deserialize, Copy, PartialEq, Eq)]
pub enum TestStatus {
    Pass,
    Fail,
    Skip,
    KnownFail,
    Regression,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WptResult {
    pub test: String,
    pub status: TestStatus,
    pub duration_ms: u64,
    pub message: Option<String>,
}

/// Expectations database entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpectationEntry {
    pub test: String,
    pub expected: TestStatus,
    pub reason: Option<String>,
    /// KYVELIX-WKA95: declare that this expectation is allowed to shadow a
    /// `baseline.json` promise — i.e. the baseline says `Pass` and the test
    /// still observes a non-`Pass` status on purpose.
    ///
    /// Before WKA95 the expectation simply won, so such a deviation was
    /// silent: 32 entries sat on a baseline-`Pass` promise and the reported
    /// REG count could not see a real regression hiding behind one of them.
    /// Now every masked regression is printed and exits the run non-zero
    /// unless the entry carries `"masked_ok": true` **and** a non-empty
    /// `reason` — an intentional deviation has to be declared, never implied.
    /// An empty/missing reason on a `masked_ok` entry is treated as a
    /// violation (a bare flag is not a justification).
    #[serde(default)]
    pub masked_ok: bool,
}

impl ExpectationEntry {
    /// KYVELIX-WKA95: a `masked_ok` flag only counts when it carries an
    /// actual justification. `"masked_ok": true` with no `reason` is a
    /// violation, not a declaration.
    fn masks_ok(&self) -> bool {
        self.masked_ok
            && self
                .reason
                .as_deref()
                .map(|r| !r.trim().is_empty())
                .unwrap_or(false)
    }
}

/// WPT runner configuration
#[derive(Debug, Clone)]
pub struct WptConfig {
    pub wpt_root: PathBuf,
    pub expectations_path: PathBuf,
    pub baseline_path: PathBuf,
    pub subsets: Vec<String>,
    pub update_baseline: bool,
    pub verbose: bool,
    pub max_tests: Option<usize>,
    pub filter: Option<String>,
    /// Discovery only: print the test list and exit (no engine, no server).
    pub dry_run: bool,
    /// KYVELIX-W69: explicit results file (default: results.json next to the
    /// baseline). Lets long runs keep their own results file instead of the
    /// shared tests/wpt/results.json.
    pub results_path: Option<PathBuf>,
    /// KYVELIX-W69: --skip-done resumes a timed-out run — tests already
    /// present in the results file are not re-run.
    ///
    /// KYVELIX-W108A: resume now MERGES. The prior results file is loaded
    /// into the in-memory result set before the run starts, so a skipped
    /// test keeps its recorded status and the final write is the UNION of
    /// the old and new entries (new/updated entries win). Previously the
    /// skipped tests were dropped outright and `save_results` overwrote the
    /// file with only the freshly-run tests — a resume silently discarded
    /// every earlier result (it cost a full dom/ re-run).
    pub skip_done: bool,
    /// KYVELIX-W108A: --check-expectations lints the expectations database
    /// and exits WITHOUT running any test. Reports entries whose `reason`
    /// blames a missing fixture / 404 while the fixture server now resolves
    /// that path (stale reason), plus entries whose test file is absent from
    /// the vendored corpus (dead entry). Read-only: expectations.json is
    /// never rewritten — the controller updates baselines.
    pub check_expectations: bool,
    /// KYVELIX-W114A: --require-engine-env hard-errors when WPT_ENGINE_BIN
    /// is unset. Long verification runs pin the engine explicitly; this flag
    /// turns an accidental unpinned run — which would silently measure
    /// whatever binary the fallback search finds, possibly a stale build —
    /// into a fail-fast error instead.
    pub require_engine_env: bool,
    /// KYVELIX-W296A: JS backend for the engine (e.g. "jsc", "quickjs").
    /// Defaults to `"jsc"` (the engine's default backend). When `Some`, the
    /// engine is spawned with `--js-backend <kind>`; `None` falls back to the
    /// engine default (JSC on a default `backend-jsc` build).
    pub js_backend: Option<String>,
    /// KYVELIX-WKA43: per-test DCL budgets in effect for this run (flag > env
    /// > default). Printed in the summary so a slow-but-correct fixture is
    /// never scored as a failure by an accident of host load.
    pub timeouts: WptTimeouts,
    /// KYVELIX-WKA105: hard setup gate. When set (the `kyvelix-wpt` binary
    /// always sets it), the resolved corpus root is preflighted and every
    /// selected `.any.js`/`.window.js` test's META support scripts are checked
    /// against it BEFORE the first test runs. Any unresolvable body or support
    /// script aborts the run with a named non-zero error instead of scoring
    /// fake per-test failures (WKA92: 138 flips, plausible summary, exit 0).
    /// Left `false` by the unit tests, which build synthetic corpora.
    pub setup_preflight: bool,
}

impl Default for WptConfig {
    fn default() -> Self {
        // KYVELIX-WKA105: the corpus root and the expectations/baseline homes
        // are DERIVED (runner-binary ascent / build tree), never CWD-relative.
        // The binary prefers [`WptConfig::for_root`] with the root it has
        // already resolved + preflighted; this default exists for library
        // callers and the unit tests.
        Self::for_root(crate::wpt_paths::derive_wpt_root_lossy())
    }
}

impl WptConfig {
    /// KYVELIX-WKA105: a config anchored to an ALREADY resolved corpus root —
    /// the expectations/baseline defaults are derived from `root` and nothing
    /// is looked up relative to the process CWD (no derivation warning either).
    pub fn for_root(root: PathBuf) -> Self {
        let expectations_path = crate::wpt_paths::default_meta_path(&root, "expectations.json");
        let baseline_path = crate::wpt_paths::default_meta_path(&root, "baseline.json");
        Self {
            expectations_path,
            baseline_path,
            wpt_root: root,
            subsets: vec![
                "html/syntax/parsing".to_string(),
                "html/dom".to_string(),
                "dom".to_string(),
                "url".to_string(),
                "css/cssom".to_string(),
            ],
            update_baseline: false,
            verbose: false,
            max_tests: None,
            filter: None,
            dry_run: false,
            results_path: None,
            skip_done: false,
            check_expectations: false,
            require_engine_env: false,
            js_backend: Some("jsc".to_string()),
            timeouts: WptTimeouts::from_env(),
            setup_preflight: false,
        }
    }
}

/// KYVELIX-W69: atomic file write (tmp + rename) — concurrent readers of the
/// shared results.json/baseline.json never observe a partial file.
fn write_atomic(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!("{}.tmp", name));
    fs::write(&tmp, content)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// WPT test metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WptTest {
    pub path: String,
    pub subset: String,
    pub is_manual: bool,
    /// Crashtests (crashtests/ dirs) carry no testharness: they PASS if the
    /// page loads without killing the engine.
    pub is_crashtest: bool,
    pub timeout_ms: Option<u64>,
}

// =================================================================
// KYVELIX-W114A: engine binary resolution — announce, warn, require
//
// The runner used to pick the most-recently-modified engine candidate
// silently: a run could measure a stale binary with no warning (that cost
// W111A a void 'after' run). Resolution now carries provenance (path,
// mtime, size), is announced once at startup, warns loudly when the
// fallback binary predates the sources, and can hard-require an explicit
// WPT_ENGINE_BIN pin.
//
// KYVELIX-W117A: the machinery lives in `crate::engine_resolve` so the
// .dat corpus runner and the bench gate share it; this file keeps only
// the runner-specific wiring (config flag, once-per-run announcement).
// =================================================================

/// WPT runner
pub struct WptRunner {
    config: WptConfig,
    expectations: HashMap<String, ExpectationEntry>,
    baseline: HashMap<String, TestStatus>,
    results: Vec<WptResult>,
    cdp_ws_url: Option<String>,
    server_process: Option<std::process::Child>,
    /// KYVELIX-WKA62: PGID of the current engine (== its PID, set by
    /// `port_guard::spawn_engine_in_group`) so `stop_server` can reap the whole
    /// process group deterministically.
    server_pgid: Option<i32>,
    /// KYVELIX-WKA62: every engine PID this run spawned (bounded to the last
    /// 8). A port held by one of these is *our own* leftover and may be
    /// killed by exact PID; anything else is foreign and aborts the run.
    engine_pids: Vec<u32>,
    /// KYVELIX-WKA62: the port actually in use. `None` until the first
    /// `start_server`; if the configured port turns out to be held by our own
    /// stuck engine, the guard moves to a free port and it is pinned here so
    /// every later restart agrees.
    cdp_port: Option<u16>,
    fixture_server: Option<WptServer>,
    /// KYVELIX-W114A: the resolved engine binary + provenance, cached after
    /// the first resolution. The per-test loop restarts the engine before
    /// every test, so resolving (and announcing) once per run keeps the
    /// startup banner exactly once.
    engine: Option<engine_resolve::EngineResolution>,
    /// KYVELIX-W131A: last 8 KiB of the CURRENT engine's stderr, refilled on
    /// every engine (re)start. A dead engine takes the CDP WebSocket with it,
    /// so the transport error alone says nothing about why; this is what
    /// turns "Connection reset without closing handshake" into
    /// "memory allocation of N bytes failed".
    engine_stderr: std::sync::Arc<std::sync::Mutex<String>>,
}

impl WptRunner {
    pub fn new(config: WptConfig) -> Self {
        let expectations = Self::load_expectations(&config.expectations_path).unwrap_or_default();
        let baseline = Self::load_baseline(&config.baseline_path).unwrap_or_default();
        
        Self {
            config,
            expectations,
            baseline,
            results: Vec::new(),
            cdp_ws_url: None,
            server_process: None,
            server_pgid: None,
            engine_pids: Vec::new(),
            cdp_port: None,
            fixture_server: None,
            engine: None,
            engine_stderr: std::sync::Arc::new(std::sync::Mutex::new(String::new())),
        }
    }

    fn load_expectations(path: &Path) -> Result<HashMap<String, ExpectationEntry>> {
        if !path.exists() {
            return Ok(HashMap::new());
        }
        let content = fs::read_to_string(path)?;
        let entries: Vec<ExpectationEntry> = serde_json::from_str(&content)?;
        Ok(entries.into_iter().map(|e| (e.test.clone(), e)).collect())
    }

    /// KYVELIX-W551A: baseline.json format — a JSON object mapping WPT test
    /// path -> raw expected `TestStatus` (`Pass`/`Fail`/`KnownFail`). Derived
    /// run results (`Regression`) are NEVER valid baseline values. Pre-W546A
    /// `--update-baseline` could persist the derived `Regression` status (42
    /// poisoned entries); `sanitize_baseline` conservatively demotes any such
    /// legacy entry to `Fail` (the raw status behind a Pass->Fail regression)
    /// so it cannot survive a load/save cycle or hide future failures.
    fn load_baseline(path: &Path) -> Result<HashMap<String, TestStatus>> {
        if !path.exists() {
            return Ok(HashMap::new());
        }
        let content = fs::read_to_string(path)?;
        let mut entries: HashMap<String, TestStatus> = serde_json::from_str(&content)?;
        let demoted = sanitize_baseline(&mut entries);
        if demoted > 0 {
            eprintln!(
                "[wpt] baseline: demoted {} legacy Regression entr{} to Fail (W551A)",
                demoted,
                if demoted == 1 { "y" } else { "ies" }
            );
        }
        Ok(entries)
    }

    fn save_baseline(&self) -> Result<()> {
        let content = serde_json::to_string_pretty(&self.baseline)?;
        write_atomic(&self.config.baseline_path, &content)
    }

    fn save_results(&self) -> Result<()> {
        let content = serde_json::to_string_pretty(&self.results)?;
        write_atomic(&self.results_path(), &content)
    }

    /// KYVELIX-W108A: the single source of truth for where results live —
    /// `--results PATH` when given, else `results.json` next to the baseline.
    /// Every reader (resume set, merge seed) and the writer must agree.
    pub fn results_path(&self) -> PathBuf {
        self.config
            .results_path
            .clone()
            .unwrap_or_else(|| self.config.baseline_path.with_file_name("results.json"))
    }

    /// KYVELIX-W108A: read a results file written by an earlier run.
    ///
    /// Tolerant by design: a missing file (first run) and an unparsable file
    /// (truncated by a kill mid-`fs::write` before the atomic rename existed,
    /// or hand-edited) both yield an empty set so a resume degrades to a full
    /// re-run instead of failing. Duplicate keys keep the LAST entry, matching
    /// the "newest wins" rule used when merging.
    pub fn load_results(path: &Path) -> Vec<WptResult> {
        let content = match fs::read_to_string(path) {
            Ok(c) => c,
            Err(_) => return Vec::new(),
        };
        let parsed: Vec<WptResult> = match serde_json::from_str(&content) {
            Ok(v) => v,
            Err(e) => {
                eprintln!(
                    "warning: results file {} is unreadable ({}); treating as empty",
                    path.display(),
                    e
                );
                return Vec::new();
            }
        };
        Self::dedupe_results(parsed)
    }

    /// Collapse duplicate test keys, keeping the last occurrence, and
    /// preserving first-seen ordering so a merged results file stays stable
    /// across runs (diff-friendly).
    pub fn dedupe_results(results: Vec<WptResult>) -> Vec<WptResult> {
        let mut order: Vec<String> = Vec::with_capacity(results.len());
        let mut by_test: HashMap<String, WptResult> = HashMap::new();
        for r in results {
            if !by_test.contains_key(&r.test) {
                order.push(r.test.clone());
            }
            by_test.insert(r.test.clone(), r);
        }
        order.into_iter().map(|t| by_test.remove(&t).unwrap()).collect()
    }

    /// KYVELIX-W108A: insert-or-replace by test path. A test re-run during a
    /// resume updates its prior entry in place (no duplicate key in the
    /// merged file); a test seen for the first time is appended.
    pub fn record_result(&mut self, result: WptResult) {
        if let Some(slot) = self.results.iter_mut().find(|r| r.test == result.test) {
            *slot = result;
        } else {
            self.results.push(result);
        }
    }

    /// KYVELIX-W108A: seed the in-memory result set from the prior results
    /// file so a `--skip-done` resume writes the UNION (prior statuses for
    /// tests not re-run + fresh statuses for the rest) instead of clobbering
    /// the file with only the newly-run tests.
    ///
    /// Returns the number of carried-forward entries.
    pub fn merge_prior_results(&mut self) -> usize {
        if !self.config.skip_done {
            return 0;
        }
        let prior = Self::load_results(&self.results_path());
        if prior.is_empty() {
            return 0;
        }
        let carried = prior.len();
        // Prior entries first (stable order), then anything already recorded
        // this run — `record_result` dedupes on the shared key.
        let mut merged = prior;
        merged.extend(self.results.drain(..));
        self.results = Self::dedupe_results(merged);
        carried
    }

    /// KYVELIX-W69: persist results (+ baseline when updating) after every
    /// test, so a runner timeout / host kill never loses completed work.
    fn persist(&self) {
        let _ = self.save_results();
        if self.config.update_baseline {
            let _ = self.save_baseline();
        }
    }

    /// Start the kyvelix server
    pub async fn start_server(&mut self) -> Result<()> {
        let binary = self.engine_resolution()?.path;

        // KYVELIX-WKA62: take the CDP port through the port guard instead of
        // a plain `TcpListener::bind` probe.
        //
        // WKA47 showed that the old probe aborted the WHOLE run ("port N is
        // already bound") whenever the previous test's engine had left a
        // `TIME_WAIT` residue on the listening port — `std::net` does not set
        // `SO_REUSEADDR`, while the engine (`tokio::net::TcpListener`) does,
        // so the engine could always have rebound. The guard now (a) probes
        // reuse-aware, (b) waits with backoff for a previous engine that is
        // still dying, (c) kills OUR OWN leftover engine by exact PID, and
        // (d) only aborts for a FOREIGN holder, naming its PID/cmdline.
        let configured_port = cdp_port();
        let port = match self.cdp_port {
            Some(p) => p,
            None => configured_port,
        };
        // Clone (≤8 u32) so the mutable `self.cdp_port` assignment below is not
        // entangled with the borrow the await holds.
        let own_pids = self.engine_pids.clone();
        match port_guard::wait_or_steal(port, port_guard::release_budget(), &own_pids).await {
            Ok(port_guard::PortOutcome::Ready { port: p, waited, probes }) => {
                if waited >= std::time::Duration::from_millis(1) {
                    println!(
                        "[wpt] CDP port {} released after {} ms ({} probes) — previous engine reaped",
                        p,
                        waited.as_millis(),
                        probes
                    );
                }
            }
            Ok(port_guard::PortOutcome::Stolen { port: p, previous, waited }) => {
                println!(
                    "[wpt] CDP port {} was held by our own previous engine (pid {:?}); took it back after {} ms{}",
                    port,
                    previous,
                    waited.as_millis(),
                    if p == port { String::new() } else { format!(" — switched to free port {}", p) }
                );
                self.cdp_port = Some(p);
            }
            Err(e) => anyhow::bail!("{}", e),
        }
        let cdp_port = self.cdp_port.unwrap_or(configured_port);
        // Pin the effective port so every later restart agrees (a steal may
        // have moved it, and re-diagnosing the configured port each time would
        // be wasted work).
        self.cdp_port = Some(cdp_port);

        // Defense-in-depth: cap engine address space (ulimit -v) so a parser
        // runaway aborts the engine instead of OOM-killing the host (known
        // tokenizer-bug class, AGENTS.md).
        // KYVELIX-W131A: the cap is load-bearing — see
        // `engine_resolve::DEFAULT_ENGINE_VLIMIT_KB`. It is also overridable
        // (`WPT_ENGINE_VLIMIT_KB`, 0 disables) so an operator can give a
        // legitimate heavy page headroom without a rebuild.
        // KYVELIX-W187A/W336A: the default is 16 GiB, not 1 GiB — W184A measured
        // ~6.8 MB per live frame realm, so a ~105-iframe page legitimately
        // needs ~1.06 GB and the old 1 GiB default killed the engine mid-test
        // (characterSet-normalization). See
        // `engine_resolve::DEFAULT_ENGINE_VLIMIT_KB`.
        // KYVELIX-W189A: the spawn line itself is built by the shared
        // `engine_exec_command`, so the `.dat` runner provably uses the same
        // cap (it used to hardcode its own 1 GiB).
        let vlimit_kb = engine_vlimit_kb();
        let mut spawn_cmd = engine_exec_command(&binary, cdp_port, vlimit_kb);
        if let Some(ref backend) = self.config.js_backend {
            spawn_cmd.push_str(" --js-backend ");
            spawn_cmd.push_str(backend);
        }
        // KYVELIX-WKA62: spawn as its own process-group leader so `stop_server`
        // can SIGKILL the whole engine tree by exact PGID (= this PID) and
        // `wait()` on the PID. Deterministic reap: a grandchild left behind by
        // a `bash` that never reached `exec` (failed `ulimit`) can no longer
        // survive as an orphan holding the CDP port.
        let mut spawn = Command::new("bash");
        spawn
            .arg("-c")
            .arg(spawn_cmd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("KYVELIX_WPT_CDP_PORT", cdp_port.to_string());
        let mut child = port_guard::spawn_engine_in_group(&mut spawn)
            .context("Failed to spawn kyvelix binary")?;
        self.server_pgid = Some(child.id() as i32);
        self.engine_pids.push(child.id());
        // Bound the recorded-PID history: only the last few engines can
        // plausibly still hold the port.
        if self.engine_pids.len() > 8 {
            let drop_n = self.engine_pids.len() - 8;
            self.engine_pids.drain(..drop_n);
        }

        let stdout = child.stdout.take().context("No stdout")?;
        let reader = std::io::BufReader::new(stdout);

        // KYVELIX-W131A: ALWAYS keep the engine's stderr in a bounded buffer.
        // A dead engine takes the CDP WebSocket with it, which used to surface
        // as a bare "Connection reset without closing handshake" with no hint
        // of why. `url/failure.html` for instance aborts with
        // "memory allocation of N bytes failed" (the vlimit guard catching a
        // runaway) — that line is the whole diagnosis.
        let stderr_tail = self.engine_stderr.clone();
        {
            // Fresh engine → fresh buffer: a stale tail from a previous
            // engine must not be attributed to this one.
            let mut g = match stderr_tail.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            g.clear();
        }
        if let Some(stderr) = child.stderr.take() {
            let sink = stderr_tail.clone();
            let log_path = std::env::var("WPT_ENGINE_LOG").ok();
            std::thread::spawn(move || {
                use std::io::Read;
                let mut sr = stderr;
                let mut buf = [0u8; 4096];
                loop {
                    match sr.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
                            if let Some(p) = &log_path {
                                use std::io::Write;
                                if let Ok(mut f) = std::fs::OpenOptions::new()
                                    .create(true)
                                    .append(true)
                                    .open(p)
                                {
                                    let _ = f.write_all(chunk.as_bytes());
                                }
                            }
                            // Keep only the last 8 KiB — enough for a panic or
                            // allocator message, bounded for a chatty engine.
                            let mut g = match sink.lock() {
                                Ok(g) => g,
                                Err(p) => p.into_inner(),
                            };
                            g.push_str(&chunk);
                            if g.len() > 8192 {
                                let cut = g.len() - 8192;
                                let _ = g.drain(..cut);
                            }
                        }
                        Err(_) => break,
                    }
                }
            });
        }

        // Read stdout lines on a helper thread so the readiness wait has a hard
        // deadline even if the engine prints nothing (reader.lines() would
        // otherwise block forever).
        let (tx, rx) = std::sync::mpsc::channel::<std::io::Result<String>>();
        std::thread::spawn(move || {
            for line in reader.lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });

        let deadline = Instant::now() + Duration::from_millis(STARTUP_TIMEOUT_MS);
        let mut ws_url = None;
        loop {
            let remaining = match deadline.checked_duration_since(Instant::now()) {
                Some(r) => r,
                None => {
                    let _ = child.kill();
                    let _ = child.wait();
                    anyhow::bail!(
                        "Timeout ({}ms) waiting for CDP server ready",
                        STARTUP_TIMEOUT_MS
                    );
                }
            };
            match rx.recv_timeout(remaining) {
                Ok(Ok(line)) => {
                    if line.contains("DevTools listening on") {
                        if let Some(idx) = line.find("ws://") {
                            ws_url = Some(line[idx..].trim().to_string());
                        }
                        break;
                    }
                }
                Ok(Err(e)) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    anyhow::bail!("failed reading engine stdout: {}", e);
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    anyhow::bail!(
                        "Timeout ({}ms) waiting for CDP server ready",
                        STARTUP_TIMEOUT_MS
                    );
                }
            }
        }

        let ws_url = ws_url.context("No WebSocket URL found in output")?;
        self.cdp_ws_url = Some(ws_url);
        self.server_process = Some(child);

        // Give server a moment to settle
        tokio::time::sleep(Duration::from_millis(100)).await;
        Ok(())
    }

    /// Stop the kyvelix server.
    ///
    /// KYVELIX-WKA62: deterministic reap — SIGKILL the engine's process group
    /// by exact PGID (never a pattern match), then `wait()` on the PID so no
    /// zombie survives and the PID cannot be recycled while we still reference
    /// it. The port is released by the kernel as part of that teardown; the
    /// *next* `start_server` waits (reuse-aware) for it instead of aborting.
    pub fn stop_server(&mut self) {
        if let Some(mut child) = self.server_process.take() {
            let pgid = self.server_pgid.take();
            port_guard::reap_engine(&mut child, pgid);
        }
    }

    /// KYVELIX-W114A: resolve the engine binary from the environment
    /// (WPT_ENGINE_BIN pin) or the fallback search, attaching provenance
    /// (mtime/size) and the staleness signal. Printing lives in
    /// [`WptRunner::engine_resolution`] so the banner appears once per run.
    ///
    /// KYVELIX-W117A: the resolution rules themselves live in
    /// [`crate::engine_resolve`] — shared with the .dat corpus runner and
    /// the bench gate.
    fn find_release_binary(require_env: bool) -> Result<engine_resolve::EngineResolution> {
        engine_resolve::resolve_engine_binary(
            // An empty WPT_ENGINE_BIN is a mistake, not a pin — treated as
            // unset so the fallback search (or --require-engine-env) applies.
            engine_resolve::engine_env_pin().as_deref(),
            &engine_resolve::engine_candidate_paths(),
            Some(Path::new(engine_resolve::ENGINE_SOURCE_ROOT)),
            require_env,
        )
    }

    /// KYVELIX-W114A: resolve the engine binary ONCE per run, announce it
    /// (path + mtime + size), and warn loudly when the fallback search
    /// picked a binary older than the current sources.
    ///
    /// The per-test loop restarts the engine before every test, so the
    /// resolution is cached: the banner prints exactly once, at startup.
    fn engine_resolution(&mut self) -> Result<engine_resolve::EngineResolution> {
        if let Some(resolution) = &self.engine {
            return Ok(resolution.clone());
        }
        let resolution = Self::find_release_binary(self.config.require_engine_env)?;
        // Always announce exactly which binary this run measures — a silent
        // fallback to a stale build is what cost W111A a void 'after' run.
        if engine_resolve::announce(&resolution, "wpt") {
            eprintln!(
                "[wpt] WARNING: --require-engine-env turns an unset WPT_ENGINE_BIN into a hard error."
            );
        }
        self.engine = Some(resolution.clone());
        Ok(resolution)
    }

    /// Discover WPT tests in the configured subsets
    pub fn discover_tests(&self) -> Result<Vec<WptTest>> {
        let mut tests = Vec::new();
        
        for subset in &self.config.subsets {
            let subset_path = self.config.wpt_root.join(subset);
            if !subset_path.exists() {
                if self.config.verbose {
                    eprintln!("Subset path does not exist: {}", subset_path.display());
                }
                continue;
            }
            
            Self::walk_tests(&self.config.wpt_root, &subset_path, subset, &mut tests)?;
        }
        
        // Apply substring filter (dev iteration aid).
        if let Some(filter) = &self.config.filter {
            tests.retain(|t| t.path.contains(filter.as_str()));
        }

        // Apply max_tests limit
        if let Some(max) = self.config.max_tests {
            tests.truncate(max);
        }
        
        Ok(tests)
    }

    /// *.any.js (multi-global; only the window variant is runnable — the
    /// engine has no workers) and *.window.js are testharness tests served
    /// via a generated HTML wrapper. *.worker.js variants are skipped.
    fn is_js_test(path: &Path) -> bool {
        let name = path.file_name().map_or(String::new(), |n| n.to_string_lossy().to_string());
        name.ends_with(".any.js") || name.ends_with(".window.js")
    }

    /// Upstream WPT (tools/manifest/sourcefile.py `in_non_test_dir`) treats
    /// these as non-test locations; mirror them so generator templates and
    /// support files are never discovered as tests:
    ///   * `common/` at the repo root
    ///   * any path segment named `resources`, `support` or `tools`
    ///     (`tools/` holds generator scripts and Jinja2 templates — e.g.
    ///     `fetch/metadata/tools/templates/*.sub.html` — which reference
    ///     testharness.js but are not runnable tests; W239A: 37 spurious
    ///     "zero sub-tests" failures in fetch/metadata)
    ///   * the `css21/archive`, `css/CSS2/archive` and `css/common` prefixes
    const ROOT_NON_TEST_DIRS: &'static [&'static str] = &["common"];
    const NON_TEST_DIR_NAMES: &'static [&'static str] = &["resources", "support", "tools"];
    const NON_TEST_PATH_PREFIXES: &'static [&'static [&'static str]] = &[
        &["css21", "archive"],
        &["css", "CSS2", "archive"],
        &["css", "common"],
    ];

    fn is_non_test_dir(root: &Path, dir: &Path) -> bool {
        let rel = match dir.strip_prefix(root) {
            Ok(r) => r,
            Err(_) => return false,
        };
        let parts: Vec<&str> = rel.iter().filter_map(|c| c.to_str()).collect();
        if parts.is_empty() {
            return false; // the WPT root itself
        }
        if Self::ROOT_NON_TEST_DIRS.contains(&parts[0]) {
            return true;
        }
        if parts.iter().any(|p| Self::NON_TEST_DIR_NAMES.contains(p)) {
            return true;
        }
        Self::NON_TEST_PATH_PREFIXES.iter().any(|prefix| {
            parts.len() >= prefix.len() && parts[..prefix.len()] == prefix[..]
        })
    }

    fn walk_tests(root: &Path, dir: &Path, subset: &str, tests: &mut Vec<WptTest>) -> Result<()> {
        // Upstream applies the non-test rules to the directory itself too
        // (e.g. an explicit `common` subset must yield nothing).
        if Self::is_non_test_dir(root, dir) {
            return Ok(());
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();

            if path.is_dir() {
                // WPT convention (mirrored from upstream's manifest):
                // support files live in resources/, support/ and tools/
                // dirs — never treat them as tests.
                if Self::is_non_test_dir(root, &path) {
                    continue;
                }
                Self::walk_tests(root, &path, subset, tests)?;
            } else if path.extension().map_or(false, |ext| ext == "html")
                || Self::is_js_test(&path)
            {
                // Test path relative to the WPT root (matches the URL space
                // served by the fixture server).
                let rel_path = path
                    .strip_prefix(root)
                    .map(|p| p.to_string_lossy().to_string())
                    .with_context(|| format!("path {} not under root {}", path.display(), root.display()))?;
                let test_path = rel_path.replace('\\', "/");
                
                // Check if it's a manual test (contains "manual" in path or has specific meta)
                let is_manual = test_path.contains("manual") || test_path.contains("-manual.");

                // WPT manifest rules: a .html file is only a test if it
                // references testharness.js (testharness test) or lives in a
                // crashtests/ dir (crashtest). Legacy visual files (e.g.
                // foreign_content_*.html) are not tests upstream — skip them.
                let is_crashtest = test_path.split('/').any(|seg| seg == "crashtests");
                // *.any.js / *.window.js are always testharness tests (the
                // fixture server wraps them in generated HTML); only .html
                // files need the testharness-reference check.
                let is_js = Self::is_js_test(&path);
                if !is_crashtest && !is_js {
                    let references_harness = fs::read_to_string(&path)
                        .map(|c| c.contains("testharness"))
                        .unwrap_or(false);
                    if !references_harness {
                        continue;
                    }
                }

                tests.push(WptTest {
                    path: test_path,
                    subset: subset.to_string(),
                    is_manual,
                    is_crashtest,
                    timeout_ms: None,
                });
            }
        }
        Ok(())
    }

    /// Run a single WPT test via CDP.
    ///
    /// Variant-aware: a file declaring `<meta name="variant" content="...">`
    /// is run ONCE PER VARIANT, each as a fresh page load (`path + variant`),
    /// so a variant never inherits another's DOM mutations. The reported
    /// result keeps the FILE path as its key (baseline/expectations are keyed
    /// by file), and its status is the WORST across variants — Pass only when
    /// every variant passes. Files with no variant meta run exactly once (no
    /// query), preserving the original single-load behavior.
    pub async fn run_test(&mut self, test: &WptTest) -> Result<WptResult> {
        let start = Instant::now();
        let server_port = self
            .fixture_server
            .as_ref()
            .map(|s| s.port())
            .unwrap_or(WPT_SERVER_PORT);
        // KYVELIX-W263A: the document host is the non-numeric name `localhost`
        // (the fixture listener still binds 127.0.0.1; the engine pins
        // `localhost`/`*.localhost` onto it — `wpt_is_fixture_host`). The
        // loopback IP form broke every corpus derivation that appends a
        // label to the document host (cors-cookies.any.js's
        // `local.replace("http://", "http://www.")` produced the
        // unparseable `http://www.127.0.0.1:{port}` — a numeric-suffixed
        // host is routed through the URL spec's IPv4 parser and rejected).
        // `localhost` is a single-label host with no eTLD+1, exactly like
        // the IP, so the cross-site relations the shim documents are
        // unchanged.
        let base_url = format!("http://localhost:{}/{}", server_port, test.path);

        let variants = Self::discover_variants(&self.config.wpt_root, &test.path);
        // Each entry is (variant-query, page-url). No variants → one plain load.
        let loads: Vec<(String, String)> = if variants.is_empty() {
            vec![(String::new(), base_url.clone())]
        } else {
            variants
                .iter()
                .map(|q| (q.clone(), format!("{}{}", base_url, q)))
                .collect()
        };

        let mut failures: Vec<(String, String)> = Vec::new();
        for (variant_q, url) in &loads {
            // Clone the ws URL per load: a crash-restart replaces it, and we
            // must not hold an immutable borrow of `self` across the &mut
            // restart calls below.
            let ws_url = self
                .cdp_ws_url
                .as_ref()
                .context("CDP not connected")?
                .clone();
            let mut result = self.run_test_via_cdp(&ws_url, url, test).await;
            // Engine crash resilience: if the engine died (a previous load
            // overflowed/aborted it), restart it once and retry this load so
            // one crasher doesn't cascade into spurious FAILs.
            if result.is_err()
                && result
                    .as_ref()
                    .err()
                    .map_or(false, |e| e.to_string().contains("Connection refused"))
            {
                eprintln!(
                    "  engine unreachable — restarting and retrying {} ({})",
                    test.path,
                    if variant_q.is_empty() { "base" } else { variant_q }
                );
                self.stop_server();
                tokio::time::sleep(Duration::from_millis(200)).await;
                match self.start_server().await {
                    Ok(()) => {
                        let ws_url2 = self
                            .cdp_ws_url
                            .as_ref()
                            .context("CDP not connected")?
                            .clone();
                        result = self.run_test_via_cdp(&ws_url2, url, test).await;
                    }
                    Err(e) => result = Err(e),
                }
            }
            if let Err(e) = result {
                // KYVELIX-W131A: a dead engine takes the CDP WebSocket with
                // it, so the transport error ("Connection reset without
                // closing handshake") says nothing about WHY. Append the
                // engine's stderr tail — e.g. "memory allocation of N bytes
                // failed" from the vlimit guard catching a runaway — so the
                // failure is diagnosable from results.json alone.
                let mut msg = e.to_string();
                // The stderr reader thread may not have drained the engine's
                // final words yet (an abort writes them as it dies), so give
                // it a moment before concluding there is nothing to say.
                let mut tail = String::new();
                for _ in 0..5 {
                    tail = match self.engine_stderr.lock() {
                        Ok(g) => g.clone(),
                        Err(p) => p.into_inner().clone(),
                    };
                    if !tail.trim().is_empty() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                let tail = tail.trim();
                if !tail.is_empty() {
                    // Console mirror of the results.json message: an engine
                    // that died is the single most useful thing to see while
                    // watching a run.
                    eprintln!(
                        "  [{}] engine stderr: {}",
                        test.path,
                        tail.lines().next().unwrap_or("")
                    );
                    msg.push_str(" — engine stderr: ");
                    msg.push_str(tail);
                }
                failures.push((variant_q.clone(), msg));
            }
        }
        let duration_ms = start.elapsed().as_millis() as u64;

        if failures.is_empty() {
            return Ok(WptResult {
                test: test.path.clone(),
                status: TestStatus::Pass,
                duration_ms,
                message: None,
            });
        }
        // Aggregate: Fail if ANY variant failed. A single-load (no-variant)
        // file keeps the raw error message; a multi-variant file reports which
        // variants failed so the cause is visible.
        let message = if loads.len() == 1 {
            failures.into_iter().next().map(|(_, m)| m).unwrap_or_default()
        } else {
            let detail = failures
                .iter()
                .map(|(q, m)| format!("[{}] {}", if q.is_empty() { "base" } else { q }, m))
                .collect::<Vec<_>>()
                .join("; ");
            format!("{} of {} variants failed: {}", failures.len(), loads.len(), detail)
        };
        Ok(WptResult {
            test: test.path.clone(),
            status: TestStatus::Fail,
            duration_ms,
            message: Some(message),
        })
    }

    /// Discover the variant query strings a test file declares via
    /// `<meta name="variant" content="...">`.
    ///
    /// KYVELIX-W200A: WPT convention — EVERY `<meta name="variant">` declares
    /// one separate load, whatever query it carries. The old implementation
    /// split only `?include=`/`?exclude=` on pages containing the literal
    /// `subsetTestByKey` and only `?file=` on html5lib runner pages, so
    /// convention-following variants were never exercised:
    /// `innertext-with-white-spaces.html` (12 `?white-space=…` metas) ran ONE
    /// query-less load, `handler-count.html` (`?document`/`?window`/
    /// `?element`) ran once, the render-blocking pages (`?empty`/`?top`/
    /// `?nested`/…) ran once — every declared variant silently skipped. The
    /// gating is gone; each meta is one load, exactly as wptrunner runs them.
    ///
    /// Splitting: one meta's content is normally ONE query. A `|`-joined list
    /// (`?a=1 | ?b=2`, synthetic-test style) is still split — but ONLY at a
    /// `|` whose following piece starts with `?`. Every real-corpus `|` is a
    /// regex alternation INSIDE a query (`?exclude=(file|javascript|mailto)`,
    /// `?include=(Document|Window)`, `?exclude=(Document|Window|HTML.+)`); the
    /// piece after such a `|` starts with a bare token, never `?`, so those
    /// queries survive intact. Duplicates are dropped (first wins) so a
    /// repeated meta cannot double-load an identical page.
    ///
    /// Only `.html` files carry these metas — `*.any.js` / `*.window.js` are
    /// left unchanged (single run).
    fn discover_variants(wpt_root: &Path, test_path: &str) -> Vec<String> {
        if !test_path.ends_with(".html") {
            return Vec::new();
        }
        let content = match fs::read_to_string(wpt_root.join(test_path)) {
            Ok(c) => c,
            Err(_) => return Vec::new(),
        };
        let mut variants: Vec<String> = Vec::new();
        // Walk every `<meta ...>` tag; WPT attribute order is name-then-content
        // but we tolerate either order and single/double/unquoted values.
        let lower = content.to_lowercase();
        let mut search_from = 0usize;
        while let Some(rel) = lower[search_from..].find("<meta") {
            let tag_start = search_from + rel;
            let after = tag_start + "<meta".len();
            // Require a tag-name boundary so `<metadata` (SVG) is not matched.
            let is_tag = content[after..]
                .chars()
                .next()
                .map_or(true, |c| c.is_whitespace() || c == '/' || c == '>');
            if !is_tag {
                search_from = after;
                continue;
            }
            let tag = match content[tag_start..].find('>') {
                Some(e) => &content[tag_start..=tag_start + e],
                None => &content[tag_start..],
            };
            let name = extract_meta_attr(tag, "name").unwrap_or_default();
            if name.eq_ignore_ascii_case("variant") {
                if let Some(value) = extract_meta_attr(tag, "content") {
                    for q in split_variant_content(&value) {
                        if !variants.iter().any(|v| *v == q) {
                            variants.push(q);
                        }
                    }
                }
            }
            search_from = tag_start + tag.len();
        }
        variants
    }

    /// KYVELIX-W131A: one-shot page-state snapshot for the failure path of
    /// [`Self::run_test_via_cdp`], used to explain a missing
    /// `window.__kyvelix_results`.
    ///
    /// Returns a short human-readable string (or `None` when the engine did
    /// not answer at all) covering the four ways the harness can be absent:
    /// the page never navigated (still `about:blank`), the harness script
    /// 404'd / never executed, the page navigated somewhere else after the
    /// harness ran, or the harness ran but the poll lost the race.
    ///
    /// Deliberately best-effort: every failure mode here degrades to `None`
    /// and the original error message is preserved verbatim.
    async fn page_state_diag(
        &self,
        sink: &mut futures::stream::SplitSink<
            tokio_tungstenite::WebSocketStream<
                tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
            >,
            Message,
        >,
        stream: &mut futures::stream::SplitStream<
            tokio_tungstenite::WebSocketStream<
                tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
            >,
        >,
        session_id: &str,
    ) -> Option<String> {
        // A single expression so the whole snapshot costs ONE round-trip.
        // Guarded per-field: a throwing getter must not lose the rest.
        let expr = r#"JSON.stringify((function() {
            function safe(f, d) { try { return f(); } catch (e) { return d; } }
            var r = safe(function () { return document.readyState; }, "?");
            var u = safe(function () { return String(location.href); }, "?");
            var h = safe(function () { return typeof window.__kyvelix_results; }, "?");
            var n = safe(function () { return window.__kyvelix_results ? window.__kyvelix_results.tests.length : -1; }, -1);
            var t = safe(function () { return document.getElementsByTagName("script").length; }, -1);
            var b = safe(function () { return document.title; }, "?");
            var s = safe(function () { return document.documentElement ? document.documentElement.outerHTML.length : -1; }, -1);
            var tags = safe(function () {
                return Array.prototype.map.call(document.querySelectorAll("*"), function (e) { return e.tagName; }).join(",");
            }, "?");
            var o = safe(function () { return document.documentElement.outerHTML; }, "?");
            return { readyState: r, href: u, harness: h, tests: n, scripts: t, title: b, htmlLen: s, tags: tags, html: o };
        })())"#;
        let msg = json!({
            "id": 99,
            "method": "Runtime.evaluate",
            "params": { "expression": expr, "returnByValue": true },
            "sessionId": session_id
        });
        timeout(
            Duration::from_millis(READ_TIMEOUT_MS),
            sink.send(Message::Text(msg.to_string())),
        )
        .await
        .ok()?
        .ok()?;
        let deadline = Instant::now() + Duration::from_millis(READ_TIMEOUT_MS);
        while Instant::now() < deadline {
            let next = timeout(Duration::from_millis(READ_TIMEOUT_MS), stream.next()).await;
            let msg = match next {
                Ok(Some(Ok(m))) => m,
                _ => return None,
            };
            if let Message::Text(text) = msg {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                if v.get("id").and_then(|x| x.as_u64()) == Some(99) {
                    let value = v
                        .get("result")
                        .and_then(|r| r.get("result"))
                        .and_then(|r| r.get("value"))
                        .and_then(|s| s.as_str())?;
                    return Some(value.to_string());
                }
            }
        }
        None
    }

    /// KYVELIX-W623A: resolve the per-test DCL budget from the test's WPT
    /// `<meta name=timeout>` (`long` 60 s / `short` 10 s / `default` 30 s),
    /// falling back to [`TEST_TIMEOUT_MS`]. An explicit [`WptTest::timeout_ms`]
    /// (if ever populated upstream) wins. Reads the on-disk source document;
    /// a missing/unreadable file degrades to the default tier.
    fn declared_timeout_ms(&self, test: &WptTest) -> u64 {
        if let Some(ms) = test.timeout_ms {
            return ms;
        }
        let kind = fs::read_to_string(self.config.wpt_root.join(&test.path))
            .ok()
            .and_then(|html| parse_meta_timeout_kind(&html))
            .unwrap_or(WptTimeoutKind::Default);
        resolved_timeout_ms(kind, &self.config.timeouts)
    }

    async fn run_test_via_cdp(&self, ws_url: &str, test_url: &str, test: &WptTest) -> Result<TestStatus> {
        let request = ws_url.into_client_request()?;
        let (ws_stream, _) = timeout(
            Duration::from_millis(5000),
            tokio_tungstenite::connect_async(request)
        ).await??;
        let (mut sink, mut stream) = ws_stream.split();

        // Enable required domains
        let enable_domains = [
            ("Runtime.enable", json!({})),
            ("Page.enable", json!({})),
            ("Log.enable", json!({})),
        ];

        for (i, (method, params)) in enable_domains.iter().enumerate() {
            let msg = json!({
                "id": i + 1,
                "method": method,
                "params": params
            });
            timeout(Duration::from_millis(READ_TIMEOUT_MS), sink.send(Message::Text(msg.to_string())))
                .await
                .context("timeout sending CDP message (engine wedged?)")??;
            // Wait for response (bounded per-read AND total: an event
            // flood defeats per-read timeouts alone).
            let wait_start = Instant::now();
            loop {
                if wait_start.elapsed() > Duration::from_secs(30) {
                    anyhow::bail!("Total timeout waiting for {} response (event flood?)", method);
                }
                let msg = match timeout(Duration::from_millis(READ_TIMEOUT_MS), stream.next()).await {
                    Ok(Some(m)) => m?,
                    Ok(None) => anyhow::bail!("WebSocket closed waiting for {} response", method),
                    Err(_) => anyhow::bail!("Timeout ({}ms) waiting for {} response", READ_TIMEOUT_MS, method),
                };
                if let Message::Text(text) = msg {
                    let v: serde_json::Value = serde_json::from_str(&text)?;
                    if v.get("id").and_then(|x| x.as_u64()) == Some(i as u64 + 1) {
                        break;
                    }
                }
            }
        }

        // Create target
        let create_msg = json!({
            "id": 10,
            "method": "Target.createTarget",
            "params": { "url": "about:blank" }
        });
        timeout(Duration::from_millis(READ_TIMEOUT_MS), sink.send(Message::Text(create_msg.to_string())))
                .await
                .context("timeout sending Target.createTarget (engine wedged?)")??;
        let target_id: Option<String>;
        let wait_start = Instant::now();
        loop {
            if wait_start.elapsed() > Duration::from_secs(30) {
                anyhow::bail!("Total timeout waiting for Target.createTarget (event flood?)");
            }
            let msg = match timeout(Duration::from_millis(READ_TIMEOUT_MS), stream.next()).await {
                Ok(Some(m)) => m?,
                Ok(None) => anyhow::bail!("WebSocket closed waiting for Target.createTarget"),
                Err(_) => anyhow::bail!("Timeout ({}ms) waiting for Target.createTarget", READ_TIMEOUT_MS),
            };
            if let Message::Text(text) = msg {
                let v: serde_json::Value = serde_json::from_str(&text)?;
                if v.get("id").and_then(|x| x.as_u64()) == Some(10) {
                    target_id = v.get("result")
                        .and_then(|r| r.get("targetId"))
                        .and_then(|t| t.as_str())
                        .map(|s| s.to_string());
                    break;
                }
            }
        }
        let target_id = target_id.unwrap_or_default();
        if target_id.is_empty() {
            anyhow::bail!("Failed to create target");
        }

        // Attach to target
        let attach_msg = json!({
            "id": 11,
            "method": "Target.attachToTarget",
            "params": { "targetId": target_id, "flatten": true }
        });
        timeout(Duration::from_millis(READ_TIMEOUT_MS), sink.send(Message::Text(attach_msg.to_string())))
                .await
                .context("timeout sending Target.attachToTarget (engine wedged?)")??;
        let session_id: Option<String>;
        let wait_start = Instant::now();
        loop {
            if wait_start.elapsed() > Duration::from_secs(30) {
                anyhow::bail!("Total timeout waiting for Target.attachToTarget (event flood?)");
            }
            let msg = match timeout(Duration::from_millis(READ_TIMEOUT_MS), stream.next()).await {
                Ok(Some(m)) => m?,
                Ok(None) => anyhow::bail!("WebSocket closed waiting for Target.attachToTarget"),
                Err(_) => anyhow::bail!("Timeout ({}ms) waiting for Target.attachToTarget", READ_TIMEOUT_MS),
            };
            if let Message::Text(text) = msg {
                let v: serde_json::Value = serde_json::from_str(&text)?;
                if v.get("id").and_then(|x| x.as_u64()) == Some(11) {
                    session_id = v.get("result")
                        .and_then(|r| r.get("sessionId"))
                        .and_then(|s| s.as_str())
                        .map(|s| s.to_string());
                    break;
                }
            }
        }
        let session_id = session_id.unwrap_or_default();
        if session_id.is_empty() {
            anyhow::bail!("Failed to attach to target");
        }

        // Enable Runtime in session
        let enable_session_msg = json!({
            "id": 12,
            "method": "Runtime.enable",
            "params": {},
            "sessionId": session_id
        });
        timeout(Duration::from_millis(READ_TIMEOUT_MS), sink.send(Message::Text(enable_session_msg.to_string())))
                .await
                .context("timeout sending session Runtime.enable (engine wedged?)")??;
        let wait_start = Instant::now();
        loop {
            if wait_start.elapsed() > Duration::from_secs(30) {
                anyhow::bail!("Total timeout waiting for session Runtime.enable (event flood?)");
            }
            let msg = match timeout(Duration::from_millis(READ_TIMEOUT_MS), stream.next()).await {
                Ok(Some(m)) => m?,
                Ok(None) => anyhow::bail!("WebSocket closed waiting for session Runtime.enable"),
                Err(_) => anyhow::bail!("Timeout ({}ms) waiting for session Runtime.enable", READ_TIMEOUT_MS),
            };
            if let Message::Text(text) = msg {
                let v: serde_json::Value = serde_json::from_str(&text)?;
                if v.get("id").and_then(|x| x.as_u64()) == Some(12) {
                    break;
                }
            }
        }

        // Navigate to test URL
        let navigate_msg = json!({
            "id": 13,
            "method": "Page.navigate",
            "params": { "url": test_url },
            "sessionId": session_id
        });
        timeout(Duration::from_millis(READ_TIMEOUT_MS), sink.send(Message::Text(navigate_msg.to_string())))
                .await
                .context("timeout sending Page.navigate (engine wedged?)")??;
        
        // Wait for navigation to complete (domContentEventFired)
        let mut nav_complete = false;
        let nav_start = Instant::now();
        // KYVELIX-W623A: honour the test's declared WPT timeout
        // (`<meta name=timeout>`); `long` gives iframe-heavy pages their
        // WPT-granted 60 s instead of the 30 s default.
        let test_timeout_ms = self.declared_timeout_ms(test);
        while let Ok(Some(msg)) = timeout(Duration::from_millis(test_timeout_ms), stream.next()).await {
            let msg = msg?;
            if let Message::Text(text) = msg {
                let v: serde_json::Value = serde_json::from_str(&text)?;
                if v.get("method").and_then(|m| m.as_str()) == Some("Page.domContentEventFired") {
                    nav_complete = true;
                    break;
                }
                // Also check for navigation response
                if v.get("id").and_then(|x| x.as_u64()) == Some(13) {
                    if v.get("error").is_some() {
                        anyhow::bail!("Navigation failed: {}", v["error"]);
                    }
                }
            }
            if nav_start.elapsed() > Duration::from_millis(test_timeout_ms) {
                anyhow::bail!("Navigation timeout");
            }
        }

        if !nav_complete {
            // KYVELIX-W131A: a bare "domContentEventFired not received" gave
            // no clue whether the engine never emitted the event, the page was
            // still parsing, or the engine had died. Dump the page state (one
            // extra round-trip) so the failure is triageable without a rerun.
            let mut detail = String::from("domContentEventFired not received");
            if let Some(state) = self
                .page_state_diag(&mut sink, &mut stream, session_id.as_str())
                .await
            {
                detail.push_str(" — page state: ");
                detail.push_str(&state);
            }
            anyhow::bail!(detail);
        }

        // Crashtest: no testharness — PASS iff the page loaded and the
        // engine survived to answer.
        if test.is_crashtest {
            let close_msg = json!({
                "id": 15,
                "method": "Target.closeTarget",
                "params": { "targetId": target_id }
            });
            let _ = sink.send(Message::Text(close_msg.to_string())).await;
            return Ok(TestStatus::Pass);
        }

        // Poll the mini testharness (window.__kyvelix_results) until the
        // harness marks itself complete (all tests done, async included).
        // Each Runtime.evaluate also pumps page timers, driving
        // setTimeout-based async tests forward.
        let poll_expr = r#"JSON.stringify((typeof window.__kyvelix_results !== 'undefined') ? window.__kyvelix_results : null)"#;
        let poll_start = Instant::now();
        let mut harness: Option<serde_json::Value> = None;
        // KYVELIX-AGENTB-POLLTRACE (M10 WPT poll-stall diagnosis): per-poll
        // trace behind WPT_POLL_TRACE=1 — poll idx, elapsed, inner read
        // duration, response size, subtest count, complete flag, and the
        // count of interleaved (non-id-14) messages seen during the read.
        let poll_trace = std::env::var("WPT_POLL_TRACE").is_ok();
        let mut poll_idx: u64 = 0;
        // KYVELIX-W200A: adaptive harness-poll budget.
        //
        // Three failure modes are fixed here, all observed on real corpus
        // pages:
        //
        // 1. A page that registers its subtests up front and executes them
        //    in ONE synchronous burst (`url/failure.html`: ~1191 subtests,
        //    completes at ~160 s) cannot answer any `Runtime.evaluate` until
        //    the burst ends — the poll queues behind the page's own
        //    execution on the engine's JS lane. The old flat 60 s inner read
        //    cap aborted such a page mid-run ("Runtime.evaluate poll
        //    failed") even though it completes correctly. The inner read
        //    cap is now `HARNESS_POLL_LEASH_MS` (default 300 s, override
        //    with WPT_HARNESS_LEASH_MS): deliberately longer than the
        //    longest measured legitimate synchronous burst, still bounded
        //    so a wedged page fails — later, with a message that says why.
        //
        // 2. The outer 45 s window expired long before such a burst ended.
        //    It is now scaled by the number of registered-but-unfinished
        //    subtests seen in the latest snapshot (150 ms/subtest,
        //    measured), keeps the 45 s base for well-behaved pages, and is
        //    clamped to `HARNESS_MAX_BUDGET_MS`. Recomputed every poll so a
        //    page that registers more work mid-run is covered too.
        //
        // 3. THE STALE-SNAPSHOT RACE (found by this wave's own first fix
        //    attempt): the burst delays the poll's RESPONSE, not just its
        //    answer — `url/failure.html`'s first poll read took 191 s and
        //    returned the pre-burst snapshot (tests=1, complete=false). The
        //    45 s window had already expired by then, so the loop quit on
        //    that stale snapshot and reported "Loading data…" (still
        //    pending) instead of the page's real 1175-subtest outcome. A
        //    read longer than `HARNESS_BUSY_READ_MS` therefore restarts the
        //    window (busy time is progress); prompt reads keep it running;
        //    `hard_deadline` caps the total regardless.
        let leash_ms = std::env::var(HARNESS_LEASH_ENV_VAR)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(HARNESS_POLL_LEASH_MS);
        let mut budget_ms = HARNESS_POLL_TIMEOUT_MS;
        // KYVELIX-W200A: two deadlines, because a long poll read is not idle
        // waiting. `url/failure.html`'s FIRST poll read took 191 s (the
        // page's ~1175-subtest synchronous burst queued the evaluate behind
        // itself) and returned a stale 1-test snapshot; the flat 45 s window
        // had already expired, so the loop quit before a second poll could
        // observe completion. A read longer than HARNESS_BUSY_READ_MS is
        // therefore treated as page progress and RESTARTS the window; a
        // prompt read (an idle page still working) keeps it running, so a
        // page that answers but never completes still fails at the original
        // budget. `hard_deadline` is absolute: no page holds the runner
        // longer than HARNESS_MAX_BUDGET_MS however busy it stays.
        let hard_deadline = poll_start + Duration::from_millis(HARNESS_MAX_BUDGET_MS);
        let mut window_deadline = poll_start + Duration::from_millis(budget_ms);
        loop {
            let now = Instant::now();
            if now >= window_deadline || now >= hard_deadline {
                break;
            }
            let eval_msg = json!({
                "id": 14,
                "method": "Runtime.evaluate",
                "params": { "expression": poll_expr, "returnByValue": true },
                "sessionId": session_id
            });
            timeout(Duration::from_millis(READ_TIMEOUT_MS), sink.send(Message::Text(eval_msg.to_string())))
                .await
                .context("timeout sending Runtime.evaluate poll (engine wedged?)")??;
            let mut got_response = false;
            let inner_start = Instant::now();
            let mut interleaved: u64 = 0;
            let mut resp_len: usize = 0;
            loop {
                // Total cap: an event flood defeats the per-read timeout.
                // KYVELIX-W200A: was a flat 60 s, which aborted pages whose
                // synchronous subtest burst queues the poll behind itself
                // (url/failure.html completes at ~160 s). Now the
                // yield-aware leash: bounded, generous, env-overridable.
                if inner_start.elapsed() > Duration::from_millis(leash_ms) {
                    break;
                }
                let next = timeout(Duration::from_millis(leash_ms), stream.next()).await;
                let msg = match next {
                    Ok(Some(msg)) => msg?,
                    _ => break,
                };
                if let Message::Text(text) = msg {
                    let v: serde_json::Value = serde_json::from_str(&text)?;
                    if v.get("id").and_then(|x| x.as_u64()) == Some(14) {
                        got_response = true;
                        resp_len = text.len();
                        if let Some(value) = v
                            .get("result")
                            .and_then(|r| r.get("result"))
                            .and_then(|r| r.get("value"))
                            .and_then(|s| s.as_str())
                        {
                            // KYVELIX-AGENTB-POLLSTALL (M10 WPT url/ poll-stall
                            // fix): QuickJS's JSON.stringify escapes LONE
                            // surrogates as `\udXXX` in test names
                            // (urltestdata/IdnaTestV2 carry surrogate-bearing
                            // inputs). serde_json rejects unpaired surrogate
                            // escapes, so this parse used to fail silently and
                            // every poll kept the stale pre-registration
                            // snapshot — the page had completed (898 subtests)
                            // while the runner saw "Loading data…" pending for
                            // the whole 45s window. Python's json (the wave-25
                            // raw-CDP repro) accepts lone surrogates, hence
                            // "passes in 2 polls". Rewrite unpaired escapes to
                            // \uFFFD before parsing; valid pairs are preserved.
                            let clean = sanitize_lone_surrogate_escapes(value);
                            let parsed: serde_json::Value =
                                serde_json::from_str(&clean).unwrap_or(serde_json::Value::Null);
                            if !parsed.is_null() {
                                harness = Some(parsed);
                            } else if poll_trace {
                                // KYVELIX-AGENTB-POLLTRACE: the snapshot still
                                // failed to parse — print the serde error with
                                // context around the failure position.
                                if let Err(e) = serde_json::from_str::<serde_json::Value>(&clean) {
                                    let pos = e.column();
                                    let lo = pos.saturating_sub(120);
                                    let hi = (pos + 120).min(clean.len());
                                    eprintln!(
                                        "[POLLTRACE {}] poll={} PARSE-ERROR {} at line {} col {} ctx=...{}...",
                                        test.path,
                                        poll_idx,
                                        e,
                                        e.line(),
                                        pos,
                                        clean[lo..hi].escape_debug()
                                    );
                                }
                            }
                        }
                        break;
                    } else {
                        interleaved += 1;
                    }
                }
            }
            if !got_response {
                // KYVELIX-W200A: with the yield-aware leash this now means
                // the page held the engine's JS lane longer than the leash
                // (a synchronous burst beyond ~300 s) or the engine wedged —
                // say so, instead of the bare old message.
                anyhow::bail!(
                    "Runtime.evaluate poll failed (no reply within {} ms leash — page held the JS lane (synchronous subtest burst?) or the engine wedged)",
                    leash_ms
                );
            }
            if poll_trace {
                let n_tests = harness
                    .as_ref()
                    .and_then(|h| h.get("tests").and_then(|t| t.as_array()).map(|a| a.len()))
                    .unwrap_or(0);
                let complete = harness
                    .as_ref()
                    .and_then(|h| h.get("complete").and_then(|c| c.as_bool()))
                    .unwrap_or(false);
                eprintln!(
                    "[POLLTRACE {}] poll={} elapsed={}ms inner={}ms resp={}B tests={} complete={} interleaved={}",
                    test.path,
                    poll_idx,
                    poll_start.elapsed().as_millis(),
                    inner_start.elapsed().as_millis(),
                    resp_len,
                    n_tests,
                    complete,
                    interleaved
                );
            }
            poll_idx += 1;
            // KYVELIX-W200A: re-scale the outer budget from the latest
            // snapshot. Registered-but-unfinished subtests (status 3 =
            // NOTRUN) each earn a per-subtest slice; the 45 s base stays
            // for pages that register nothing or finish promptly, and the
            // hard cap bounds pathological pages. Recomputed every poll so
            // a page that registers more work mid-run is covered too.
            if let Some(h) = harness.as_ref() {
                if let Some(arr) = h.get("tests").and_then(|t| t.as_array()) {
                    let pending = arr
                        .iter()
                        .filter(|t| t.get("status").and_then(|s| s.as_i64()) == Some(3))
                        .count() as u64;
                    budget_ms = budget_ms.max(harness_poll_budget_ms(pending));
                }
            }
            // KYVELIX-W200A: a long read means the page held the JS lane
            // (synchronous burst) — that time is progress, so restart the
            // window from NOW. Without this, a burst longer than the base
            // budget expires the window while the poll is still in flight
            // and the runner quits on a stale pre-burst snapshot (exactly
            // the url/failure.html failure: poll 0 answered at 191 s with
            // tests=1, then the loop exited before poll 1 could see the
            // completed 1175-subtest run).
            if harness_window_restarts(inner_start.elapsed().as_millis() as u64) {
                window_deadline = Instant::now() + Duration::from_millis(budget_ms);
            }
            let complete = harness
                .as_ref()
                .and_then(|h| h.get("complete"))
                .and_then(|c| c.as_bool())
                .unwrap_or(false);
            if complete {
                break;
            }
            tokio::time::sleep(Duration::from_millis(HARNESS_POLL_INTERVAL_MS)).await;
        }

        // KYVELIX-W131A: the bare "results not found" message gave the next
        // wave nothing to work with — it cannot distinguish a page that never
        // loaded (wrong URL / navigation silently replaced) from a page whose
        // harness script never executed (404, engine script-execution gap)
        // from a page that navigated away after the harness ran. Snapshot the
        // page BEFORE closing the target (a closed target stops answering),
        // and only on the failure path, so the happy path pays nothing.
        let missing_harness_diag = if harness.is_none() {
            self.page_state_diag(&mut sink, &mut stream, session_id.as_str())
                .await
        } else {
            None
        };

        // Close the per-test target so long runs don't accumulate tabs.
        let close_msg = json!({
            "id": 15,
            "method": "Target.closeTarget",
            "params": { "targetId": target_id }
        });
        let _ = sink.send(Message::Text(close_msg.to_string())).await;

        let Some(harness) = harness else {
            anyhow::bail!(
                "testharness results not found (no __kyvelix_results){}",
                missing_harness_diag
                    .map(|d| format!(" — page state: {}", d))
                    .unwrap_or_default()
            );
        };
        if std::env::var("WPT_DEBUG").is_ok() {
            eprintln!("WPT_DEBUG harness: {}", serde_json::to_string(&harness).unwrap_or_default());
        }
        // Harness status: 0 = OK, non-zero = failure. Map to Pass/Fail with
        // the first failing sub-test message.
        let status_num = harness
            .get("status")
            .and_then(|s| s.as_i64())
            .unwrap_or(-1);
        if status_num == 0 {
            // Also require every sub-test to have passed (status 0). A
            // testharness file always defines at least one test, so an
            // EMPTY tests array means the page's scripts never ran (a
            // 404'd resource or a harness gap) — a vacuous pass we must
            // classify as Fail, never Pass.
            let tests_arr = harness.get("tests").and_then(|t| t.as_array());
            let all_pass = tests_arr
                .map(|arr| {
                    !arr.is_empty()
                        && arr.iter().all(|t| t.get("status").and_then(|s| s.as_i64()) == Some(0))
                })
                .unwrap_or(false);
            if all_pass {
                return Ok(TestStatus::Pass);
            }
            // Zero sub-tests with status 0: the harness ran but registered
            // nothing (missing resources / harness gap) — never a Pass.
            if tests_arr.map(|arr| arr.is_empty()).unwrap_or(true) {
                anyhow::bail!("testharness ran zero sub-tests (missing resources or harness gap)");
            }
        }
        let first_fail = harness
            .get("tests")
            .and_then(|t| t.as_array())
            .and_then(|arr| {
                arr.iter()
                    .find(|t| t.get("status").and_then(|s| s.as_i64()) != Some(0))
            })
            .cloned();
        let detail = first_fail
            .and_then(|t| {
                let name = t.get("name").and_then(|n| n.as_str()).unwrap_or("?");
                let msg = t.get("message").and_then(|m| m.as_str()).unwrap_or("");
                Some(format!("{}: {}", name, msg))
            })
            .unwrap_or_else(|| format!("harness status {}", status_num));
        anyhow::bail!("testharness: {}", detail)
    }

    /// Run all discovered tests
    pub async fn run_all(&mut self) -> Result<()> {
        if self.config.dry_run {
            let tests = self.discover_tests()?;
            for t in &tests {
                println!("{}", t.path);
            }
            println!("Discovered {} WPT tests (dry run)", tests.len());
            return Ok(());
        }
        // No engine here: the per-test loop starts a fresh one before each
        // test (isolation; boot is ~2ms).

        // KYVELIX-W114A: resolve + announce the engine binary ONCE at
        // startup (path + mtime + size, plus a loud warning when the
        // fallback search picked a stale build). Resolved before the
        // fixture server binds its port so a `--require-engine-env`
        // violation fails fast. The per-test loop reuses this resolution
        // instead of re-resolving before every test.
        self.engine_resolution()?;

        // Fixture server: serves the WPT corpus + mini testharness.
        let wpt_root = self
            .config
            .wpt_root
            .canonicalize()
            .unwrap_or_else(|_| self.config.wpt_root.clone());
        let fixture = WptServer::start(wpt_root)
            .await
            .context("failed to start WPT fixture server")?;
        println!("Fixture server on 127.0.0.1:{}", fixture.port());
        self.fixture_server = Some(fixture);

        let tests = self.discover_tests()?;
        println!("Discovered {} WPT tests", tests.len());

        // KYVELIX-WKA105: hard setup gate — runs BEFORE the first test scores
        // anything. A corpus root that is not the vendored corpus, or a
        // selected test whose META support scripts do not resolve under it,
        // aborts the run here with a named setup error (non-zero). WKA92's
        // 138 fake Pass→fail flips were exactly this condition scored as test
        // failures with a healthy-looking summary.
        if self.config.setup_preflight {
            let root = self.config.wpt_root.clone();
            let root = root.canonicalize().unwrap_or(root);
            // The binary already printed the resolved paths; here the gate only
            // has to be unforgiving. A root that is not the vendored corpus
            // aborts before a single test is scored.
            let checks = crate::wpt_paths::preflight(&root, crate::wpt_paths::PREFLIGHT_REQUIRED);
            let missing: Vec<String> = checks
                .iter()
                .filter(|c| !c.present)
                .map(|c| c.rel.clone())
                .collect();
            if !missing.is_empty() {
                for m in &missing {
                    println!("  MISSING: {} (under {})", m, root.display());
                }
                anyhow::bail!(
                    "WPT setup error: the resolved corpus root {} is missing {} of {} required \
                     files ({}). Refusing to run — a partial corpus turns support-script failures \
                     into fake test failures (WKA92).",
                    root.display(),
                    missing.len(),
                    checks.len(),
                    missing.join(", ")
                );
            }
            let paths: Vec<String> = tests.iter().map(|t| t.path.clone()).collect();
            let (problems, examined, exempt) = crate::wpt_paths::validate_meta_deps(&root, &paths);
            println!(
                "WPT setup:           META-dep validation {} tests with support scripts \
                 ({} `.https.` fixtures exempt — no TLS fixture server)",
                examined, exempt
            );
            if !problems.is_empty() {
                for p in problems.iter().take(20) {
                    println!("  SETUP ERROR: {}", p);
                }
                anyhow::bail!(
                    "WPT setup error: {} of {} selected tests reference support scripts that do \
                     not resolve under the corpus root {}. Refusing to run: these would report \
                     \"testharness ran zero sub-tests\" and score as fake test failures (WKA92).",
                    problems.len(),
                    tests.len(),
                    root.display()
                );
            }
        }

        // KYVELIX-W108A: --skip-done resume — MERGE, don't clobber. The prior
        // results file is loaded into `self.results` first, so every skipped
        // test keeps its recorded status and the per-test `persist()` writes
        // the union. (Before W108A the file was rewritten with only the
        // freshly-run tests, discarding all earlier work.)
        let carried_forward = self.merge_prior_results();

        // Resume set: the tests already recorded (from a previous, timed-out
        // run) that must not be re-run.
        let skip_done_set: Option<std::collections::HashSet<String>> = if self.config.skip_done {
            let set = self
                .results
                .iter()
                .map(|r| r.test.clone())
                .collect::<std::collections::HashSet<String>>();
            println!(
                "Skip-done: {} tests already recorded ({} carried forward into the merged results)",
                set.len(),
                carried_forward
            );
            Some(set)
        } else {
            None
        };

        let mut pass_count = 0;
        let mut fail_count = 0;
        let mut known_fail_count = 0;
        let mut regression_count = 0;
        let mut status_change_count = 0;
        let mut skip_count = 0;
        // KYVELIX-WKA95: expectations may reclassify a worse raw result, but a
        // masked regression is now visible and gated. `masked` is always
        // printed; only `masked_ok` + reason keeps the exit code at zero.
        let mut masked: Vec<MaskedRegression> = Vec::new();
        let mut masked_violations = 0usize;
        let mut masked_declared = 0usize;
        let mut stale_expectations = 0usize;

        for (i, test) in tests.iter().enumerate() {
            // KYVELIX-W69: resume — skip tests already in the results file.
            if let Some(done) = &skip_done_set {
                if done.contains(&test.path) {
                    skip_count += 1;
                    continue;
                }
            }
            if test.is_manual {
                if self.config.verbose {
                    println!("  [{}/{}] SKIP (manual): {}", i + 1, tests.len(), test.path);
                }
                skip_count += 1;
                continue;
            }

            // Fresh engine per test: boot is ~2ms, and isolation kills any
            // cumulative-state wedges (a stuck page can only ever fail its
            // own test — the runner never depends on engine sanity).
            self.stop_server();
            if let Err(e) = self.start_server().await {
                anyhow::bail!("engine restart failed before test {}: {}", test.path, e);
            }

            if self.config.verbose {
                println!("  [{}/{}] Running: {}", i + 1, tests.len(), test.path);
            }

            // Per-test errors (navigation timeout, missing reply, …) count as
            // FAIL and the run continues — one bad test must not abort 101.
            let mut result = match self.run_test(test).await {
                Ok(r) => r,
                Err(e) => {
                    fail_count += 1;
                    println!("  [{}/{}] Fail: {} — {}", i + 1, tests.len(), test.path, e);
                    self.record_result(WptResult {
                        test: test.path.clone(),
                        status: TestStatus::Fail,
                        duration_ms: 0,
                        message: Some(e.to_string()),
                    });
                    self.persist();
                    continue;
                }
            };

            // KYVELIX-WKA105: a support script that stopped resolving while
            // the run was in flight (a wrapper that could not read its body or
            // a META dep) is a SETUP error — abort with the named cause rather
            // than recording the resulting "zero sub-tests" as a test failure.
            let setup_errs = crate::wpt_server::take_setup_errors();
            if !setup_errs.is_empty() {
                for e in &setup_errs {
                    println!("  SETUP ERROR: {}", e);
                }
                anyhow::bail!(
                    "WPT setup error while serving {}: {} (the corpus root is {}, resolved from \
                     the run configuration). Refusing to score these as test failures (WKA92).",
                    test.path,
                    setup_errs.join("; "),
                    self.config.wpt_root.display()
                );
            }

            // KYVELIX-W546A: remember the RAW observed status before any
            // expectations/baseline reclassification. --update-baseline must
            // persist Pass/Fail (what was observed), never the derived
            // `Regression` state: writing Regression into baseline.json made
            // every future Fail on that test invisible to Pass->Fail
            // classification (42 poisoned entries in tests/wpt/baseline.json
            // including fetch/api/redirect/redirect-keepalive.any.js).
            let raw_status = result.status;
            // KYVELIX-WKA95: one pure resolver decides the counted verdict AND
            // whether an expectation suppressed a baseline regression. The
            // expectation still gates the verdict (unchanged); what is new is
            // that a shadowed regression can no longer disappear silently.
            let verdict = resolve_verdict(
                self.baseline.get(&test.path).copied(),
                self.expectations.get(&test.path),
                raw_status,
            );
            if let Some(expectation) = self.expectations.get(&test.path) {
                let declared = expectation.masks_ok();
                if verdict.masked {
                    // Check expectations — reclassify only; the match below is the
                    // single counter (no double-counting in the summary).
                    if declared {
                        masked_declared += 1;
                    } else {
                        masked_violations += 1;
                    }
                    let reason = expectation.reason.clone().unwrap_or_default();
                    let headline = if declared {
                        "MASKED-OK (declared in expectations.json)"
                    } else {
                        "MASKED REGRESSION (expectation shadows baseline.json)"
                    };
                    // Always-on: a masked regression must be visible even
                    // without --verbose, and it survives into results.json.
                    println!(
                        "  [{}/{}] {}: {} — baseline {:?}, observed {:?}, counted {:?}{}",
                        i + 1,
                        tests.len(),
                        headline,
                        test.path,
                        self.baseline.get(&test.path).copied().unwrap_or(raw_status),
                        raw_status,
                        verdict.gated,
                        if declared {
                            format!(" (reason: {})", reason)
                        } else {
                            String::new()
                        }
                    );
                    masked.push(MaskedRegression {
                        test: test.path.clone(),
                        baseline: self.baseline.get(&test.path).copied().unwrap_or(raw_status),
                        observed: raw_status,
                        gated: verdict.gated,
                        expectation: expectation.expected,
                        declared,
                        reason,
                    });
                } else if verdict.gated == raw_status {
                    // Advisory only: the expectation reclassified nothing
                    // (the test already meets the baseline). 31 of the 32
                    // entries WKA95 cleaned up had rotted into this state, so
                    // surface the drift instead of letting it accumulate.
                    stale_expectations += 1;
                }
                let note = if verdict.masked {
                    format!(
                        "MASKED REGRESSION: baseline {:?} but observed {:?} (expectation {:?}{}) — not counted as a REG",
                        self.baseline.get(&test.path).copied().unwrap_or(raw_status),
                        raw_status,
                        expectation.expected,
                        if declared { ", masked_ok" } else { "" }
                    )
                } else {
                    String::new()
                };
                if !note.is_empty() {
                    result.message = Some(match result.message.take() {
                        Some(m) => format!("{}; {}", note, m),
                        None => note,
                    });
                }
            }
            if verdict.status_change {
                status_change_count += 1;
                let note = format!(
                    "BASELINE STATUS CHANGE: {:?} -> {:?} (not a regression)",
                    self.baseline.get(&test.path).copied().unwrap_or(raw_status),
                    raw_status
                );
                // Always-on so the change is visible even without
                // --verbose, and it survives into results.json.
                println!("  [{}/{}] {}", i + 1, tests.len(), note);
                result.message = Some(match result.message.take() {
                    Some(m) => format!("{}; {}", note, m),
                    None => note,
                });
            }
            result.status = verdict.gated;

            match result.status {
                TestStatus::Pass => pass_count += 1,
                TestStatus::Fail => fail_count += 1,
                TestStatus::KnownFail => known_fail_count += 1,
                TestStatus::Regression => regression_count += 1,
                TestStatus::Skip => skip_count += 1,
            }
            // Always-on progress so a hang is visible immediately.
            println!("  [{}/{}] {:?}: {}", i + 1, tests.len(), result.status, test.path);

            self.record_result(result.clone());

            // Update baseline if requested (raw status, see W546A note above)
            if self.config.update_baseline {
                self.baseline.insert(test.path.clone(), raw_status);
            }
            // KYVELIX-W69: persist after every test (timeout-safe).
            self.persist();
        }

        self.stop_server();
        if let Some(fixture) = self.fixture_server.take() {
            fixture.stop();
        }
        self.save_results()?;
        
        if self.config.update_baseline {
            self.save_baseline()?;
        }

        // Print summary
        println!("\n╔══════════════════════════════════════════════════════════════╗");
        println!("║  WPT RUNNER SUMMARY                                          ║");
        println!("╠══════════════════════════════════════════════════════════════╣");
        println!("║  Total tests:    {:>5}                                       ║", tests.len());
        println!("║  Passed:         {:>5}                                       ║", pass_count);
        println!("║  Failed:         {:>5}                                       ║", fail_count);
        println!("║  Known Fail:     {:>5}                                       ║", known_fail_count);
        println!("║  Regressions:    {:>5}                                       ║", regression_count);
        println!("║  Status changes: {:>5}                                       ║", status_change_count);
        println!("║  Skipped:        {:>5}                                       ║", skip_count);
        // KYVELIX-WKA95: expectations resolve the verdict, but a regression
        // they shadow is always reported. Declared masks keep exit code 0;
        // a bare mask fails the run.
        println!(
            "║  masked-regressions: {:>3}  (declared {:>3}, undeclared {:>3})     ║",
            masked.len(),
            masked_declared,
            masked_violations
        );
        println!("╚══════════════════════════════════════════════════════════════╝");
        // KYVELIX-WKA95: always-on masked list — never hidden behind --verbose.
        // `baseline` is what baseline.json promised, `observed` is the raw run
        // result, `counted` is what the summary above actually counted.
        if masked.is_empty() {
            println!("\nmasked-regressions: 0 (no expectation shadows a baseline.json promise)");
        } else {
            println!("\nmasked-regressions: {} (tests whose raw status is worse than baseline.json)", masked.len());
            for m in &masked {
                println!(
                    "  {:<9} {} — baseline {:?} -> observed {:?} -> counted {:?} (expectation {:?})",
                    if m.declared { "MASKED-OK" } else { "MASKED!" },
                    m.test,
                    m.baseline,
                    m.observed,
                    m.gated,
                    m.expectation
                );
                if m.declared {
                    println!("            declared: {}", m.reason);
                } else {
                    println!("            UNDECLARED — add \"masked_ok\": true + a reason, or delete the expectation so baseline.json governs");
                }
            }
        }
        if stale_expectations > 0 {
            println!(
                "stale-expectations: {} (expectation present but reclassified nothing — delete it so baseline.json governs)",
                stale_expectations
            );
        }
        // KYVELIX-WKA43: the budgets the run actually used. A `long` fixture
        // that needs 120-145 s of frame-realm bootstrap must not be read as a
        // semantics failure when the budget (not the engine) was the limit.
        println!("{}", self.config.timeouts.summary());
        if self.config.timeouts.long_ms != META_TIMEOUT_LONG_MS {
            println!(
                "NOTE: long-tier budget overridden ({} ms default {}) - see {}",
                self.config.timeouts.long_ms,
                META_TIMEOUT_LONG_MS,
                KNOWN_SLOW_LONG_FIXTURES.join(", ")
            );
        }

        // KYVELIX-W108A: a --skip-done resume writes the UNION of the prior
        // and current results; say how much was carried forward so the
        // summary is not misread as "only N tests exist".
        if carried_forward > 0 {
            println!(
                "Carried forward from prior results (--skip-done merge): {}",
                carried_forward
            );
            println!("Merged results file: {} entries", self.results.len());
        }

        if regression_count > 0 {
            println!("\n✗ REGRESSIONS DETECTED ({})", regression_count);
            for result in &self.results {
                if result.status == TestStatus::Regression {
                    println!("  REGRESSION: {}", result.test);
                }
            }
        }
        // KYVELIX-WKA95: an undeclared masked regression fails the run on its
        // own. Before this, an expectation could hide a baseline-Pass failure
        // forever and "0 REG" would still be printed.
        if masked_violations > 0 {
            println!(
                "\n✗ UNDECLARED MASKED REGRESSIONS ({}) — an expectation shadows baseline.json without \"masked_ok\": true + reason:",
                masked_violations
            );
            for m in masked.iter().filter(|m| !m.declared) {
                println!(
                    "  MASKED REGRESSION: {} (baseline {:?}, observed {:?}, expectation {:?})",
                    m.test, m.baseline, m.observed, m.expectation
                );
            }
        }
        // KYVELIX-WKA105: the last word on setup integrity. A support script
        // that stopped resolving during the run must never leave behind a
        // "✓ NO REGRESSIONS" summary and an exit code of 0.
        let trailing_setup_errs = crate::wpt_server::take_setup_errors();
        if !trailing_setup_errs.is_empty() {
            for e in &trailing_setup_errs {
                println!("  SETUP ERROR: {}", e);
            }
            anyhow::bail!(
                "WPT setup error: {} unresolved corpus path(s) were hit while serving tests from \
                 {} (WKA92: these must fail the run, not the tests)",
                trailing_setup_errs.len(),
                self.config.wpt_root.display()
            );
        }

        if run_exit_code(regression_count, masked_violations) != 0 {
            std::process::exit(1);
        } else if masked_declared > 0 {
            println!(
                "\n✓ NO REGRESSIONS ({} masked-regression(s) declared via \"masked_ok\": true)",
                masked_declared
            );
        } else {
            println!("\n✓ NO REGRESSIONS");
        }

        Ok(())
    }

    /// KYVELIX-W108A: lint the expectations database for stale reasons.
    ///
    /// An entry is flagged when its `reason` blames a missing / unserved
    /// fixture (see [`MISSING_FIXTURE_NEEDLES`]) but at least one fixture path
    /// named in that reason is now resolvable by the fixture server
    /// ([`crate::wpt_server::fixture_resolves`]). Those reasons were written
    /// when the fixture server 404'd the path; the server has since grown
    /// built-in routes (`/common/*` shims, `resources/WebIDLParser.js` →
    /// `interfaces/`, generated `*.any.js` wrappers) and the corpus gained
    /// vendored files, so the claim is now wrong and the entry needs
    /// re-deriving.
    ///
    /// READ-ONLY: expectations.json is never rewritten. The controller owns
    /// baseline updates.
    pub fn check_expectations(&self) -> ExpectationLint {
        let root = self
            .config
            .wpt_root
            .canonicalize()
            .unwrap_or_else(|_| self.config.wpt_root.clone());
        let mut lint = ExpectationLint {
            total_entries: self.expectations.len(),
            ..Default::default()
        };

        // Deterministic order (HashMap iteration is random) so the report is
        // diffable across runs.
        let mut entries: Vec<&ExpectationEntry> = self.expectations.values().collect();
        entries.sort_by(|a, b| a.test.cmp(&b.test));

        for entry in entries {
            let test_file = root.join(&entry.test);
            if !test_file.is_file() {
                lint.dead_tests.push(entry.test.clone());
            }
            let reason = entry.reason.as_deref().unwrap_or("");
            if !reason_blames_missing_fixture(reason) {
                continue;
            }
            let paths = fixture_paths_in_reason(reason);
            if paths.is_empty() {
                continue;
            }
            let mut now_served = Vec::new();
            let mut still_missing = Vec::new();
            for path in paths {
                // A reason may name a path relative to the test's own
                // directory (`support/test-render-blocking.js` inside
                // `html/dom/render-blocking/`) or absolute from the corpus
                // root (`/resources/idlharness.js`). Try both.
                let relative = Path::new(&entry.test)
                    .parent()
                    .map(|d| d.join(&path))
                    .filter(|p| !p.as_os_str().is_empty());
                let served = if path.contains('*') {
                    !glob_matches(&root, &path).is_empty()
                } else {
                    fixture_resolves(&root, &path)
                        || relative
                            .as_ref()
                            .map_or(false, |p| fixture_resolves(&root, &p.to_string_lossy()))
                };
                if served {
                    now_served.push(path);
                } else {
                    still_missing.push(path);
                }
            }
            if now_served.is_empty() {
                continue;
            }
            lint.flagged.push(StaleExpectation {
                test: entry.test.clone(),
                expected: entry.expected,
                reason: reason.to_string(),
                now_served,
                still_missing,
            });
        }
        lint
    }
}

/// KYVELIX-W108A: one expectations entry whose reason is (at least partly)
/// outdated — it blames a fixture the fixture server now serves.
#[derive(Debug, Clone)]
pub struct StaleExpectation {
    pub test: String,
    pub expected: TestStatus,
    pub reason: String,
    /// Fixture paths named in the reason that now resolve.
    pub now_served: Vec<String>,
    /// Fixture paths named in the reason that still do not resolve. Non-empty
    /// means only PART of the reason is stale (e.g. the fixture arrived but a
    /// separate engine gap remains).
    pub still_missing: Vec<String>,
}

/// Result of [`WptRunner::check_expectations`].
#[derive(Debug, Clone, Default)]
pub struct ExpectationLint {
    pub total_entries: usize,
    /// Entries with a stale fixture claim (see [`StaleExpectation`]).
    pub flagged: Vec<StaleExpectation>,
    /// Expectation entries whose test file is absent from the vendored
    /// corpus — they can never run, so they are dead weight.
    pub dead_tests: Vec<String>,
}

impl ExpectationLint {
    /// True when no entry needs re-deriving.
    pub fn is_clean(&self) -> bool {
        self.flagged.is_empty()
    }

    /// Entries whose ENTIRE fixture claim is stale (nothing named in the
    /// reason is still missing).
    pub fn fully_stale(&self) -> impl Iterator<Item = &StaleExpectation> {
        self.flagged
            .iter()
            .filter(|s| s.still_missing.is_empty())
    }

    /// Entries where some named fixtures arrived but others did not.
    pub fn partially_stale(&self) -> impl Iterator<Item = &StaleExpectation> {
        self.flagged
            .iter()
            .filter(|s| !s.still_missing.is_empty())
    }
}

/// Case-insensitive test for "this reason blames a missing / unserved
/// fixture". Entries that fail it are never linted — their blocker is a real
/// engine gap, not a stale fixture claim.
pub fn reason_blames_missing_fixture(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    MISSING_FIXTURE_NEEDLES
        .iter()
        .any(|n| lower.contains(n))
}

/// Case-insensitive substrings that mark a reason as blaming a missing /
/// unserved fixture.
const MISSING_FIXTURE_NEEDLES: &[&str] = &[
    "not served",
    "404",
    "not vendored",
    "missing",
    "absent",
    "fixture server",
    "unserved",
    "not available",
];

/// Extensions that mark a token as a fixture path rather than prose.
const FIXTURE_PATH_EXTENSIONS: &[&str] = &[
    "js", "mjs", "idl", "html", "xhtml", "xml", "py", "css", "json", "txt", "svg", "png",
];

/// Blank out single- and double-quoted spans.
///
/// Reasons quote code to explain a blocker
/// (`… throw on fetch('/html/…/echo-referrer-text.py') …`); those paths exist
/// but are NOT the reason's fixture claim, so linting them would be a false
/// positive. Quoted prose (`loads as 404 "Not Found"`) is equally irrelevant.
pub fn strip_quoted_spans(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut quote: Option<char> = None;
    for c in text.chars() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                    out.push(' ');
                }
            }
            None => {
                if c == '\'' || c == '"' {
                    quote = Some(c);
                    out.push(' ');
                } else {
                    out.push(c);
                }
            }
        }
    }
    out
}

/// Extract corpus-relative fixture paths named in a reason string.
///
/// A token qualifies when it contains a `/` and either ends with a known
/// fixture extension or contains a `*` glob (`/interfaces/*.idl`). Leading
/// `/` is stripped so the result is corpus-relative (what
/// [`crate::wpt_server::fixture_resolves`] expects).
pub fn fixture_paths_in_reason(reason: &str) -> Vec<String> {
    let stripped = strip_quoted_spans(reason);
    let mut out: Vec<String> = Vec::new();
    for token in stripped.split(|c: char| c.is_whitespace() || "()[]{}<>,;".contains(c)) {
        let token = token.trim_matches(|c: char| c == '.' || c == ':' || c == '!' || c == '?');
        let token = token.trim_start_matches('/');
        if token.is_empty() || !token.contains('/') {
            continue;
        }
        let ext_ok = token
            .rsplit('/')
            .next()
            .and_then(|name| name.rsplit_once('.'))
            .map_or(false, |(_, ext)| {
                FIXTURE_PATH_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
            });
        if !ext_ok && !token.contains('*') {
            continue;
        }
        if !out.iter().any(|p| p == token) {
            out.push(token.to_string());
        }
    }
    out
}

/// Expand a `*`/`?` glob against the corpus and return the matching
/// corpus-relative paths (e.g. `interfaces/*.idl` → 19 `.idl` files).
pub fn glob_matches(root: &Path, pattern: &str) -> Vec<String> {
    let pattern = pattern.trim_start_matches('/');
    let (dir, file_pat) = match pattern.rsplit_once('/') {
        Some((d, f)) => (d, f),
        None => ("", pattern),
    };
    let base = if dir.is_empty() {
        root.to_path_buf()
    } else {
        root.join(dir)
    };
    if !base.is_dir() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    let mut stack = vec![base.clone()];
    while let Some(cur) = stack.pop() {
        let entries = match fs::read_dir(&cur) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                stack.push(path);
            } else if glob_match(file_pat, &name) {
                if let Ok(rel) = path.strip_prefix(root) {
                    hits.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
    }
    hits.sort();
    hits
}

/// Iterative `*` (any run) / `?` (one char) glob match on a basename.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// KYVELIX-W108A: render the lint report and return the process exit code.
///
/// Exit code is 1 when at least one entry is flagged, 0 when clean — a lint
/// that never fails is a lint nobody reads. `dead_tests` are advisory only.
pub fn print_expectation_lint(lint: &ExpectationLint) -> i32 {
    println!("\n╔══════════════════════════════════════════════════════════════╗");
    println!("║  EXPECTATIONS LINT (--check-expectations)                    ║");
    println!("╠══════════════════════════════════════════════════════════════╣");
    println!(
        "║  Entries:        {:>5}                                       ║",
        lint.total_entries
    );
    println!(
        "║  Stale reasons:  {:>5}                                       ║",
        lint.flagged.len()
    );
    println!(
        "║  Dead test files:{:>5}                                       ║",
        lint.dead_tests.len()
    );
    println!("╚══════════════════════════════════════════════════════════════╝");

    if !lint.flagged.is_empty() {
        println!("\nSTALE REASONS (fixture now served — re-derive before updating the baseline):");
        println!("  [fully stale]  every fixture the reason blames is now served");
        println!("  [partly stale] some blamed fixtures are still missing");
        println!("  A stale reason is NOT a prediction: re-run the test to learn its real status.");
        for s in &lint.flagged {
            let kind = if s.still_missing.is_empty() {
                "fully stale"
            } else {
                "partly stale"
            };
            println!("  [{}] {} (expected {:?})", kind, s.test, s.expected);
            println!("      now served:   {}", s.now_served.join(", "));
            if !s.still_missing.is_empty() {
                println!("      still missing: {}", s.still_missing.join(", "));
            }
            println!("      reason: {}", s.reason);
        }
    }
    if !lint.dead_tests.is_empty() {
        println!("\nDEAD ENTRIES (test file absent from the vendored corpus — advisory):");
        for t in &lint.dead_tests {
            println!("  {}", t);
        }
    }
    if lint.is_clean() {
        println!("\n✓ EXPECTATIONS CLEAN — no stale fixture reasons");
        0
    } else {
        println!(
            "\n✗ {} STALE EXPECTATION(S) — expectations.json was NOT modified; the controller updates baselines",
            lint.flagged.len()
        );
        1
    }
}

/// KYVELIX-W200A: split one `<meta name="variant">` content value into
/// variant queries.
///
/// The content is normally a single query (`?white-space=pre`). A
/// `|`-joined list (`?a=1 | ?b=2`, synthetic-test style) is split — but
/// only at a `|` whose FOLLOWING piece starts with `?`. A regex alternation
/// inside a query (`?exclude=(file|javascript|mailto)`) has a bare token
/// after each `|`, never `?`, so it is never cut. Pieces are trimmed; empty
/// pieces are dropped.
fn split_variant_content(value: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut start = 0usize;
    for (i, _) in value.match_indices('|') {
        if value[i + 1..].trim_start().starts_with('?') {
            let piece = value[start..i].trim();
            if !piece.is_empty() {
                out.push(piece.to_string());
            }
            start = i + 1;
        }
    }
    let last = value[start..].trim();
    if !last.is_empty() {
        out.push(last.to_string());
    }
    out
}

/// KYVELIX-AGENTB-POLLSTALL (M10 WPT url/ poll-stall fix): rewrite
/// UNPAIRED `\ud800`–`\udfff` JSON escapes in a harness snapshot to
/// `\uFFFD` so serde_json can parse it. QuickJS's JSON.stringify emits
/// lone surrogates (present in urltestdata/IdnaTestV2 test names) as
/// `\udXXX` escapes; serde_json rejects them ("unexpected end of hex
/// escape"), which silently stalled the runner's poll loop on a stale
/// pre-registration snapshot. Valid surrogate PAIRS are preserved;
/// `\\udXXX` (a literal-text backslash, e.g. inside an outer JSON doc)
/// is left untouched by consuming `\\` as a unit.
/// KYVELIX-W551A: baseline sanitizer. `Regression` is a derived run status,
/// never a baseline expectation; demote any legacy poisoned entry to `Fail`
/// (conservative raw status) and report how many were fixed. Returns count.
fn sanitize_baseline(map: &mut HashMap<String, TestStatus>) -> usize {
    let mut demoted = 0;
    for status in map.values_mut() {
        if *status == TestStatus::Regression {
            *status = TestStatus::Fail;
            demoted += 1;
        }
    }
    demoted
}

/// KYVELIX-WKA10: outcome of comparing a raw observed status against the
/// recorded baseline entry for the same test.
///
/// This is the whole contract the runner needs; keeping it a pure function
/// (no runner state, no I/O) makes the matrix unit-testable and stops the
/// bookkeeping drifting again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BaselineVerdict {
    /// Observed matches (or improves on) the baseline — keep the raw status.
    Matches,
    /// Baseline promised `Pass` but the test observed a non-`Pass` status:
    /// a genuine regression.
    Regression,
    /// Baseline was already fail-ish (`KnownFail`) and the test now observes
    /// a raw `Fail`: a bookkeeping status change, NEVER a regression.
    StatusChange,
}

/// KYVELIX-WKA10: classify a raw observed status against its baseline entry.
///
/// Only called when a baseline entry exists (the caller checks
/// `self.baseline.get`), so there is no "untracked" arm here.
///
/// Matrix (raw observations are only `Pass`/`Fail` on the non-manual path;
/// `Skip` is handled before classification but kept total here):
///
/// | baseline    | observed | verdict      |
/// |-------------|----------|--------------|
/// | Pass        | Pass     | Matches      |
/// | Pass        | non-Pass | Regression   |
/// | Fail        | Fail     | Matches      |
/// | Fail        | Pass     | Matches      | (improvement)
/// | Fail        | Skip     | Matches      |
/// | KnownFail   | Fail     | StatusChange |
/// | KnownFail   | Pass     | Matches      | (improvement)
/// | KnownFail   | Skip     | Matches      |
/// | Regression* | Pass     | Matches      | (*should not exist post-sanitize)
/// | Regression* | non-Pass | Regression   |
/// | Skip        | any      | Matches      |
fn classify_baseline(baseline: TestStatus, observed: TestStatus) -> BaselineVerdict {
    match baseline {
        TestStatus::Pass => match observed {
            TestStatus::Pass => BaselineVerdict::Matches,
            // "Anything not Pass" fails a hard Pass promise. Skip is also
            // treated as a regression here because a test that used to run
            // and pass must not silently stop running.
            _ => BaselineVerdict::Regression,
        },
        TestStatus::KnownFail => match observed {
            TestStatus::Fail => BaselineVerdict::StatusChange,
            _ => BaselineVerdict::Matches,
        },
        // A raw Fail baseline tolerates failure: Fail stays Fail (no
        // regression); anything else is an improvement.
        TestStatus::Fail => BaselineVerdict::Matches,
        // Defensive: sanitize_baseline demotes legacy `Regression` to `Fail`
        // on load, but if one ever reaches here treat it like a Pass promise.
        TestStatus::Regression => match observed {
            TestStatus::Pass => BaselineVerdict::Matches,
            _ => BaselineVerdict::Regression,
        },
        TestStatus::Skip => BaselineVerdict::Matches,
    }
}

/// KYVELIX-WKA95: one row of the `masked` report — a test the baseline
/// promised would pass (or improve) while the expectation reclassified the
/// worse raw result into something the REG counter does not see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaskedRegression {
    pub test: String,
    /// What `baseline.json` promised.
    pub baseline: TestStatus,
    /// What was actually observed.
    pub observed: TestStatus,
    /// What the expectation turned it into (the counted verdict).
    pub gated: TestStatus,
    /// `expected` of the shadowing expectation.
    pub expectation: TestStatus,
    /// Declared deviation (`masked_ok` + non-empty reason) vs bare masking.
    pub declared: bool,
    /// The reason text (empty when the entry carries none).
    pub reason: String,
}

/// KYVELIX-WKA95: the result of gating one observed status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GatedVerdict {
    /// The status the summary counts (expectation-gated, unchanged behaviour).
    pub gated: TestStatus,
    /// `baseline KnownFail -> observed Fail`: a WKA10 bookkeeping note.
    pub status_change: bool,
    /// The expectation suppressed a regression the baseline would have flagged.
    pub masked: bool,
}

/// KYVELIX-WKA95: the per-test verdict — one pure function so the whole
/// matrix is unit-testable.
///
/// `gated` and `status_change` reproduce the pre-WKA95 behaviour exactly
/// (the expectation still decides the counted verdict, and the
/// `KnownFail -> Fail` bookkeeping note still prints). `masked` is computed
/// **independently of the expectation's verdict**: a test is masked when
/// `baseline.json` would call the raw result a regression
/// ([`BaselineVerdict::Regression`]) but an expectation exists whose
/// resolution left the counted status a non-`Regression`.
///
/// A masked regression is never invisible: `run_all` prints it in the
/// `masked` list and only tolerates it when the entry declares
/// `masked_ok` + a reason.
///
/// Matrix (baseline × expectation × observed) — see the `wka95_*` tests:
///
/// | baseline | expectation | observed | gated      | masked |
/// |----------|-------------|----------|------------|--------|
/// | Pass     | KnownFail   | Fail     | KnownFail  | yes    |
/// | Pass     | KnownFail   | Pass     | Pass       | no     |
/// | Pass     | none        | Fail     | Regression | no (REGs already counts it) |
/// | KnownFail| none        | Fail     | Fail       | no (status change, WKA10) |
/// | none     | KnownFail   | Fail     | KnownFail  | no (nothing promised) |
fn resolve_verdict(
    baseline: Option<TestStatus>,
    expectation: Option<&ExpectationEntry>,
    raw: TestStatus,
) -> GatedVerdict {
    let mut gated = raw;
    let mut status_change = false;
    if let Some(exp) = expectation {
        if exp.expected == TestStatus::KnownFail && raw == TestStatus::Fail {
            gated = TestStatus::KnownFail;
        } else if exp.expected == TestStatus::Fail && raw == TestStatus::Pass {
            gated = TestStatus::Regression;
        }
    } else if let Some(baseline_status) = baseline {
        // KYVELIX-WKA10: full status matrix, not just Pass->Fail.
        match classify_baseline(baseline_status, raw) {
            BaselineVerdict::Regression => gated = TestStatus::Regression,
            BaselineVerdict::StatusChange => status_change = true,
            BaselineVerdict::Matches => {}
        }
    }
    // KYVELIX-WKA95: the shadowing check. Only a *suppressed* baseline
    // regression is masked; an unshadowed one is already counted in
    // `Regressions:` by the branch above.
    let masked = match (baseline, expectation) {
        (Some(baseline_status), Some(_)) => {
            classify_baseline(baseline_status, raw) == BaselineVerdict::Regression
                && gated != TestStatus::Regression
        }
        _ => false,
    };
    GatedVerdict {
        gated,
        status_change,
        masked,
    }
}

/// KYVELIX-WKA95: the process exit code for a finished run.
///
/// Kept as a pure function so "a masked regression is non-zero by default"
/// is unit-tested rather than assumed: `masked_violations` counts only
/// *undeclared* masks (`masked_ok` without a reason counts as undeclared).
fn run_exit_code(regression_count: usize, masked_violations: usize) -> i32 {
    if regression_count > 0 || masked_violations > 0 {
        1
    } else {
        0
    }
}

fn sanitize_lone_surrogate_escapes(s: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    if !s.contains("\\u") {
        return Cow::Borrowed(s);
    }
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0usize;
    let mut changed = false;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() && b[i + 1] == b'u' && i + 6 <= b.len() {
            if let Ok(cp) = u32::from_str_radix(&s[i + 2..i + 6], 16) {
                if (0xd800..=0xdfff).contains(&cp) {
                    let leading = cp <= 0xdbff;
                    let mut paired = false;
                    if leading && i + 12 <= b.len() && b[i + 6] == b'\\' && b[i + 7] == b'u' {
                        if let Ok(cp2) = u32::from_str_radix(&s[i + 8..i + 12], 16) {
                            if (0xdc00..=0xdfff).contains(&cp2) {
                                paired = true;
                            }
                        }
                    }
                    if paired {
                        out.extend_from_slice(&b[i..i + 12]);
                        i += 12;
                    } else {
                        out.extend_from_slice(b"\\uFFFD");
                        i += 6;
                        changed = true;
                    }
                    continue;
                }
            }
        }
        // Escaped backslash: consume both bytes so the `u` of a following
        // literal `ud800` text is never mistaken for an escape start.
        if b[i] == b'\\' && i + 1 < b.len() && b[i + 1] == b'\\' {
            out.push(b'\\');
            out.push(b'\\');
            i += 2;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    if changed {
        match String::from_utf8(out) {
            Ok(s) => Cow::Owned(s),
            Err(_) => Cow::Borrowed(s), // unreachable: only ASCII runs changed
        }
    } else {
        Cow::Borrowed(s)
    }
}

/// Extract an attribute value from a single HTML tag string (e.g. the
/// `content` of `<meta name="variant" content="?include=x">`). Handles
/// double-quoted, single-quoted, and unquoted values, and matches the
/// attribute name on a word boundary so `name` never matches `data-name`.
fn extract_meta_attr(tag: &str, attr: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let lower = tag.to_lowercase();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find(attr) {
        let pos = from + rel;
        let end = pos + attr.len();
        // Word boundary before: the preceding char must not be a name char.
        let before_ok = pos == 0 || {
            let p = bytes[pos - 1];
            !(p.is_ascii_alphanumeric() || p == b'-' || p == b'_')
        };
        // After the name: skip whitespace, then require '='.
        let rest = tag[end..].trim_start();
        if before_ok && rest.starts_with('=') {
            let val = rest[1..].trim_start();
            let quote = val.chars().next()?;
            if quote == '"' || quote == '\'' {
                let close = val[1..].find(quote)? + 1;
                return Some(val[1..close].to_string());
            }
            // Unquoted value: up to whitespace or the tag's '>'.
            let stop = val
                .find(|c: char| c.is_whitespace() || c == '>')
                .unwrap_or(val.len());
            return Some(val[..stop].to_string());
        }
        from = end;
    }
    None
}

impl Drop for WptRunner {
    /// Never orphan the engine child: kill it even if the runner exits early
    /// (error path, panic, external timeout, etc.).
    fn drop(&mut self) {
        self.stop_server();
        if let Some(fixture) = self.fixture_server.take() {
            fixture.stop();
        }
    }
}

/// Main entry point for the WPT runner binary
pub async fn run_wpt(config: WptConfig) -> Result<()> {
    // KYVELIX-W108A: --check-expectations is a pure lint — no engine, no
    // fixture server, no test is run, and expectations.json is never written.
    if config.check_expectations {
        let runner = WptRunner::new(config);
        let lint = runner.check_expectations();
        let code = print_expectation_lint(&lint);
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }
    let mut runner = WptRunner::new(config);
    runner.run_all().await
}

#[cfg(test)]
mod tests {
    use super::*;
    // KYVELIX-W189A: the cap constant + prefix builder moved to the shared
    // `engine_resolve` home; these tests still pin them from this runner's
    // point of view (the `.dat` runner pins the same values from its own).
    use crate::engine_resolve::{engine_vlimit_prefix, DEFAULT_ENGINE_VLIMIT_KB};

    #[test]
    // KYVELIX-W551A: legacy poisoned `Regression` baseline entries demote to Fail.
    fn sanitize_baseline_demotes_derived_regression_only() {
        let mut map = HashMap::new();
        map.insert("a.html".to_string(), TestStatus::Regression);
        map.insert("b.html".to_string(), TestStatus::Pass);
        map.insert("c.html".to_string(), TestStatus::Fail);
        map.insert("d.html".to_string(), TestStatus::KnownFail);
        map.insert("e.html".to_string(), TestStatus::Regression);
        assert_eq!(sanitize_baseline(&mut map), 2);
        assert_eq!(map["a.html"], TestStatus::Fail);
        assert_eq!(map["e.html"], TestStatus::Fail);
        assert_eq!(map["b.html"], TestStatus::Pass);
        assert_eq!(map["c.html"], TestStatus::Fail);
        assert_eq!(map["d.html"], TestStatus::KnownFail);
        // Idempotent: nothing left to demote.
        assert_eq!(sanitize_baseline(&mut map), 0);
    }

    #[test]
    // KYVELIX-WKA10: the full baseline→observed classification matrix.
    fn classify_baseline_matrix() {
        use BaselineVerdict::*;
        // A hard Pass baseline: only Pass keeps it clean; ANY non-Pass is a
        // regression (including Skip — a formerly-passing test must not stop).
        assert_eq!(classify_baseline(TestStatus::Pass, TestStatus::Pass), Matches);
        assert_eq!(classify_baseline(TestStatus::Pass, TestStatus::Fail), Regression);
        assert_eq!(classify_baseline(TestStatus::Pass, TestStatus::Skip), Regression);
        assert_eq!(classify_baseline(TestStatus::Pass, TestStatus::KnownFail), Regression);

        // A raw Fail baseline: a failure is expected, not a regression; a pass
        // is an improvement; a skip is inert.
        assert_eq!(classify_baseline(TestStatus::Fail, TestStatus::Fail), Matches);
        assert_eq!(classify_baseline(TestStatus::Fail, TestStatus::Pass), Matches);
        assert_eq!(classify_baseline(TestStatus::Fail, TestStatus::Skip), Matches);
        assert_eq!(classify_baseline(TestStatus::Fail, TestStatus::KnownFail), Matches);

        // A KnownFail baseline: KnownFail→Fail is a STATUS CHANGE, never a
        // regression (this was the WKA5 mis-booking); a pass is an
        // improvement.
        assert_eq!(
            classify_baseline(TestStatus::KnownFail, TestStatus::Fail),
            StatusChange
        );
        assert_eq!(classify_baseline(TestStatus::KnownFail, TestStatus::Pass), Matches);
        assert_eq!(classify_baseline(TestStatus::KnownFail, TestStatus::Skip), Matches);
        assert_eq!(
            classify_baseline(TestStatus::KnownFail, TestStatus::KnownFail),
            Matches
        );

        // Defensive: a stray Regression baseline behaves like a Pass promise.
        assert_eq!(classify_baseline(TestStatus::Regression, TestStatus::Pass), Matches);
        assert_eq!(
            classify_baseline(TestStatus::Regression, TestStatus::Fail),
            Regression
        );

        // A Skip baseline never regresses.
        assert_eq!(classify_baseline(TestStatus::Skip, TestStatus::Fail), Matches);
    }

    #[test]
    // KYVELIX-WKA10: end-to-end integration of the classification with the
    // baseline map + raw status, mirroring exactly what run_all does.
    fn classify_baseline_status_change_is_not_regression() {
        let mut baseline = HashMap::new();
        baseline.insert("pass.html".to_string(), TestStatus::Pass);
        baseline.insert("fail.html".to_string(), TestStatus::Fail);
        baseline.insert("kf.html".to_string(), TestStatus::KnownFail);

        let apply = |path: &str, observed: TestStatus, baseline: &HashMap<String, TestStatus>| {
            // KYVELIX-WKA95: exercise the SAME resolver run_all uses (it used
            // to duplicate the classification inline, which is how the
            // expectation/baseline drift went unnoticed).
            resolve_verdict(baseline.get(path).copied(), None, observed).gated
        };

        // Pass baseline -> Fail is the only regression here.
        assert_eq!(
            apply("pass.html", TestStatus::Fail, &baseline),
            TestStatus::Regression
        );
        // Fail baseline -> Fail is a plain Fail, not a regression.
        assert_eq!(apply("fail.html", TestStatus::Fail, &baseline), TestStatus::Fail);
        // KnownFail baseline -> Fail is a status change, reported as Fail
        // (counted as failed) but never as Regression.
        assert_eq!(apply("kf.html", TestStatus::Fail, &baseline), TestStatus::Fail);
        // KnownFail baseline -> Pass is recorded as an improvement.
        assert_eq!(apply("kf.html", TestStatus::Pass, &baseline), TestStatus::Pass);
        // Untracked test is never a regression.
        assert_eq!(
            apply("new.html", TestStatus::Fail, &baseline),
            TestStatus::Fail
        );
    }

    // =================================================================
    // KYVELIX-WKA95: masked-vs-gated matrix
    //
    // The hole WKA71 found: `html/dom/historical.html` was baseline-Pass but
    // observed Fail, and it was NEVER counted as a REG because an expectation
    // shadowed the baseline (32 entries in that shape). The expectation still
    // decides the counted verdict; a masked regression must be visible and,
    // unless explicitly declared, fatal.
    // =================================================================

    fn exp(test: &str, expected: TestStatus, masked_ok: bool, reason: Option<&str>) -> ExpectationEntry {
        ExpectationEntry {
            test: test.to_string(),
            expected,
            reason: reason.map(|r| r.to_string()),
            masked_ok,
        }
    }

    #[test]
    fn wka95_expectation_masks_worse_result_without_masked_ok_is_fatal() {
        let e = exp("historical.html", TestStatus::KnownFail, false, Some("old reason"));
        let v = resolve_verdict(Some(TestStatus::Pass), Some(&e), TestStatus::Fail);
        // Verdict resolution is unchanged: the expectation still gates.
        assert_eq!(v.gated, TestStatus::KnownFail);
        // …but the shadowed baseline regression is now visible.
        assert!(v.masked);
        assert!(!e.masks_ok(), "a bare expectation is not a declaration");
        // Undeclared mask ⇒ non-zero exit even with zero REGs.
        assert_eq!(run_exit_code(0, 1), 1);

        // The same hole with `expected: Fail`, which does not reclassify a raw
        // Fail at all: the counted status stays Fail, yet the baseline `Pass`
        // promise is still shadowed (an expectation of ANY kind must not be
        // able to hide a baseline regression).
        let e = exp("masked-by-fail.html", TestStatus::Fail, false, Some("stale"));
        let v = resolve_verdict(Some(TestStatus::Pass), Some(&e), TestStatus::Fail);
        assert_eq!(v.gated, TestStatus::Fail);
        assert!(v.masked);
    }

    #[test]
    fn wka95_masked_ok_exits_zero_but_stays_in_the_masked_list() {
        let e = exp(
            "historical.html",
            TestStatus::KnownFail,
            true,
            Some("IsHTMLDDA retires named access by design; re-enable when jsrt has the slot"),
        );
        let v = resolve_verdict(Some(TestStatus::Pass), Some(&e), TestStatus::Fail);
        assert_eq!(v.gated, TestStatus::KnownFail);
        // Still masked — visible, just declared. Never silently dropped.
        assert!(v.masked);
        assert!(e.masks_ok());
        assert_eq!(run_exit_code(0, 0), 0);
    }

    #[test]
    fn wka95_masked_ok_without_reason_is_a_violation() {
        for reason in [None, Some(""), Some("   \n")] {
            let e = exp("t.html", TestStatus::KnownFail, true, reason);
            let v = resolve_verdict(Some(TestStatus::Pass), Some(&e), TestStatus::Fail);
            assert!(v.masked);
            assert!(
                !e.masks_ok(),
                "masked_ok:true with reason {:?} must not declare anything",
                reason
            );
        }
        // And a declared mask does not rescue a real regression.
        assert_eq!(run_exit_code(3, 0), 1);
    }

    #[test]
    fn wka95_no_expectation_baseline_governs() {
        // Baseline Pass + observed Fail, no expectation ⇒ plain REG (counted,
        // fatal). masked is false because nothing shadowed it.
        let v = resolve_verdict(Some(TestStatus::Pass), None, TestStatus::Fail);
        assert_eq!(v.gated, TestStatus::Regression);
        assert!(!v.masked);
        assert_eq!(run_exit_code(1, 0), 1);
        // …and a clean pass stays clean.
        let v = resolve_verdict(Some(TestStatus::Pass), None, TestStatus::Pass);
        assert_eq!(v.gated, TestStatus::Pass);
        assert!(!v.masked);
        assert_eq!(run_exit_code(0, 0), 0);
    }

    #[test]
    fn wka95_expectation_agreeing_with_baseline_is_not_masked() {
        // The 31 stale entries WKA95 deleted looked like this: the test has
        // recovered, so the expectation reclassifies nothing. Not masked —
        // but it is inert and must be flagged as stale by the runner.
        let e = exp("recovered.html", TestStatus::KnownFail, false, Some("stale"));
        let v = resolve_verdict(Some(TestStatus::Pass), Some(&e), TestStatus::Pass);
        // gated == raw ⇒ the expectation changed nothing, i.e. it is stale
        // (run_all reports those in the `stale-expectations:` advisory row).
        assert_eq!(v.gated, TestStatus::Pass);
        assert!(!v.masked);
        assert_eq!(v.gated, TestStatus::Pass);
    }

    #[test]
    fn wka95_untracked_and_status_change_are_never_masked() {
        // No baseline entry: nothing was promised, so nothing can be masked.
        let e = exp("new.html", TestStatus::KnownFail, false, None);
        let v = resolve_verdict(None, Some(&e), TestStatus::Fail);
        assert_eq!(v.gated, TestStatus::KnownFail);
        assert!(!v.masked);
        // WKA10 arm preserved: KnownFail baseline → Fail is a status change.
        let v = resolve_verdict(Some(TestStatus::KnownFail), None, TestStatus::Fail);
        assert_eq!(v.gated, TestStatus::Fail);
        assert!(v.status_change);
        assert!(!v.masked);
        // A Fail baseline tolerates failure (no mask, no REG).
        let v = resolve_verdict(Some(TestStatus::Fail), None, TestStatus::Fail);
        assert!(!v.masked);
        assert_eq!(v.gated, TestStatus::Fail);
    }

    #[test]
    fn wka95_shipped_expectations_have_no_undeclared_masks() {
        // The data-file guard: replay every shipped expectation against the
        // shipped baseline with the WORST raw status (Fail). No shipped entry
        // may shadow a baseline-Pass promise without `masked_ok` + reason.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/wpt");
        let expectations = WptRunner::load_expectations(&root.join("expectations.json"))
            .expect("expectations.json parses");
        let baseline =
            WptRunner::load_baseline(&root.join("baseline.json")).expect("baseline.json parses");
        let mut undeclared = Vec::new();
        let mut declared = Vec::new();
        for (path, e) in &expectations {
            let v = resolve_verdict(baseline.get(path).copied(), Some(e), TestStatus::Fail);
            if v.masked {
                if e.masks_ok() {
                    declared.push(path.clone());
                } else {
                    undeclared.push(path.clone());
                }
            }
        }
        assert!(
            undeclared.is_empty(),
            "undeclared masked regressions in tests/wpt/expectations.json: {:?}",
            undeclared
        );
        // Declared deviations must be rare and named — WKA95 shipped four
        // (document.all [[IsHTMLDDA]], plus the three render-blocking
        // first-paint-ordering fixtures measured flaky on PIN 3 as well). A
        // growing list is a smell: declare, don't accumulate.
        assert!(
            declared.len() <= 5,
            "too many declared masks ({}): {:?}",
            declared.len(),
            declared
        );
        // Every declared mask must carry a real justification (masks_ok
        // already enforces it; this pins the data-file side too).
        for path in &declared {
            let e = &expectations[path];
            assert!(
                e.reason.as_deref().map(|r| r.trim().len() > 20).unwrap_or(false),
                "declared mask {} needs a substantive reason",
                path
            );
        }
    }

    #[test]
    fn load_baseline_sanitizes_legacy_regression_on_disk() {
        let dir = w108a_dir("baseline-sanitize");
        let path = dir.join("baseline.json");
        write_json(
            &path,
            &serde_json::json!({"x.html": "Regression", "y.html": "Pass"}),
        );
        let loaded = WptRunner::load_baseline(&path).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded["x.html"], TestStatus::Fail);
        assert_eq!(loaded["y.html"], TestStatus::Pass);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_expectations() {
        let expectations = WptRunner::load_expectations(Path::new("nonexistent.json")).unwrap();
        assert!(expectations.is_empty());
    }

    #[test]
    // KYVELIX-AGENTB-POLLSTALL: lone-surrogate escape sanitization.
    fn sanitize_lone_surrogate_escapes_rewrites_unpaired_only() {
        use std::borrow::Cow;
        // Lone leading surrogate → U+FFFD escape.
        let s = "{\"name\":\"a\\ud800b\"}";
        assert!(matches!(sanitize_lone_surrogate_escapes(s), Cow::Owned(_)));
        let v: serde_json::Value =
            serde_json::from_str(&sanitize_lone_surrogate_escapes(s)).unwrap();
        assert_eq!(v["name"].as_str().unwrap(), "a\u{FFFD}b");
        // Lone trailing surrogate → U+FFFD escape.
        let s = "{\"name\":\"x\\udc00y\"}";
        let v: serde_json::Value =
            serde_json::from_str(&sanitize_lone_surrogate_escapes(s)).unwrap();
        assert_eq!(v["name"].as_str().unwrap(), "x\u{FFFD}y");
        // Valid pair is preserved (parses to the supplementary char).
        let s = "{\"name\":\"\\ud83d\\ude00\"}";
        let v: serde_json::Value =
            serde_json::from_str(&sanitize_lone_surrogate_escapes(s)).unwrap();
        assert_eq!(v["name"].as_str().unwrap(), "\u{1F600}");
        // Escaped-backslash literal text is untouched.
        let s = "{\"name\":\"\\\\ud800\"}";
        let out = sanitize_lone_surrogate_escapes(s);
        assert!(matches!(out, Cow::Borrowed(_)));
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["name"].as_str().unwrap(), "\\ud800");
        // No escapes at all → borrowed fast path.
        let s = "{\"name\":\"plain\"}";
        assert!(matches!(
            sanitize_lone_surrogate_escapes(s),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn extract_meta_attr_reads_quoted_and_unquoted() {
        assert_eq!(
            extract_meta_attr("<meta name=\"variant\" content=\"?include=a\">", "content").as_deref(),
            Some("?include=a")
        );
        // Attribute order reversed, single quotes.
        assert_eq!(
            extract_meta_attr("<meta content='?include=b' name='variant'>", "content").as_deref(),
            Some("?include=b")
        );
        // Unquoted value.
        assert_eq!(
            extract_meta_attr("<meta content=?include=c>", "content").as_deref(),
            Some("?include=c")
        );
        // Word boundary: `name` must not match inside `data-name`.
        assert_eq!(extract_meta_attr("<meta data-name=\"x\" content=\"?include=d\">", "name"), None);
    }

    // KYVELIX-W623A: `<meta name=timeout>` parser — the fix that gives the
    // ~105-iframe Document-characterSet-normalization-1/-2 pages their WPT
    // `long` (60 s) budget instead of the 30 s default.
    #[test]
    fn parse_timeout_kind_maps_tiers_case_insensitively_and_trims() {
        assert_eq!(parse_timeout_kind("long"), Some(WptTimeoutKind::Long));
        assert_eq!(parse_timeout_kind("LONG"), Some(WptTimeoutKind::Long));
        assert_eq!(parse_timeout_kind("  Long\t"), Some(WptTimeoutKind::Long));
        assert_eq!(parse_timeout_kind("short"), Some(WptTimeoutKind::Short));
        assert_eq!(parse_timeout_kind("default"), Some(WptTimeoutKind::Default));
        // Unrecognised / empty values are not a declared budget.
        assert_eq!(parse_timeout_kind("medium"), None);
        assert_eq!(parse_timeout_kind(""), None);
        assert_eq!(parse_timeout_kind("30"), None);
    }

    #[test]
    /// KYVELIX-WKA43: the long-tier budget is a configuration, and the
    /// summary must report exactly what the run used.
    #[test]
    fn wpt_timeouts_resolve_flag_over_env_over_default() {
        let t = WptTimeouts::default();
        assert_eq!(t.for_kind(WptTimeoutKind::Long), 300_000);
        assert_eq!(t.for_kind(WptTimeoutKind::Short), 10_000);
        assert_eq!(t.for_kind(WptTimeoutKind::Default), TEST_TIMEOUT_MS);

        // The default long tier must clear the measured need of the fixtures
        // it exists for (WKA34: 43-45 s pass / 168.6 s fail; WKA37: 120-145 s).
        assert!(
            t.long_ms >= 145_000,
            "long tier {} ms is inside the measured 120-145 s need",
            t.long_ms
        );
        assert_eq!(KNOWN_SLOW_LONG_FIXTURES.len(), 2);
        for path in KNOWN_SLOW_LONG_FIXTURES {
            assert!(path.starts_with("dom/nodes/Document-characterSet-normalization"));
        }

        // Flags win over the resolved env/default value.
        let t2 = t.with_overrides(Some(45_000), Some(600_000));
        assert_eq!(t2.for_kind(WptTimeoutKind::Default), 45_000);
        assert_eq!(t2.for_kind(WptTimeoutKind::Long), 600_000);
        assert_eq!(t2.for_kind(WptTimeoutKind::Short), 10_000, "short untouched");

        // Restoring the literal WPT spec budget is still one flag away.
        let spec = t.with_overrides(None, Some(60_000));
        assert_eq!(spec.for_kind(WptTimeoutKind::Long), 60_000);

        let summary = t2.summary();
        assert!(summary.contains("600000"), "{summary}");
        assert!(summary.contains("45000"), "{summary}");
        assert!(summary.contains("WPT_TIMEOUT_LONG_MS"), "{summary}");
        assert!(summary.contains("--timeout-long-ms"), "{summary}");
    }

    fn timeout_kind_default_ms_uses_wpt_budgets() {
        // KYVELIX-WKA43: the long tier default is 300 s, not the WPT spec 60 s
        // - the characterSet-normalization fixtures legitimately need
        // 120-145 s of per-frame realm bootstrap and were being killed at the
        // budget (WKA37/WKA34), not failing on semantics.
        assert_eq!(timeout_kind_default_ms(WptTimeoutKind::Long), 300_000);
        assert_eq!(timeout_kind_default_ms(WptTimeoutKind::Short), 10_000);
        assert_eq!(timeout_kind_default_ms(WptTimeoutKind::Default), TEST_TIMEOUT_MS);
        assert_eq!(timeout_kind_default_ms(WptTimeoutKind::Default), 30_000);
    }

    #[test]
    fn parse_meta_timeout_kind_reads_the_real_test_documents() {
        // The exact declaration in both failing corpus files.
        assert_eq!(
            parse_meta_timeout_kind("<meta name=timeout content=long>"),
            Some(WptTimeoutKind::Long)
        );
        // Quoted, reversed order, extra whitespace, mixed case.
        assert_eq!(
            parse_meta_timeout_kind("<meta content=\"Long\"  name=\"timeout\">"),
            Some(WptTimeoutKind::Long)
        );
        assert_eq!(
            parse_meta_timeout_kind("<META NAME=timeout CONTENT=SHORT>"),
            Some(WptTimeoutKind::Short)
        );
        // Full document with surrounding metas: the timeout meta is found and
        // a non-timeout `<meta charset>` does not confuse it.
        let doc = "<!doctype html><meta charset=\"utf-8\">\
                   <meta name=timeout content=long><title>t</title>";
        assert_eq!(parse_meta_timeout_kind(doc), Some(WptTimeoutKind::Long));
        // `default` tier is honoured too.
        assert_eq!(
            parse_meta_timeout_kind("<meta name=timeout content=default>"),
            Some(WptTimeoutKind::Default)
        );
    }

    #[test]
    fn parse_meta_timeout_kind_absent_or_invalid_is_none() {
        assert_eq!(parse_meta_timeout_kind("<!doctype html><title>no meta</title>"), None);
        // A charset meta with no name=timeout.
        assert_eq!(parse_meta_timeout_kind("<meta charset=utf-8>"), None);
        // timeout meta with an unrecognised value.
        assert_eq!(parse_meta_timeout_kind("<meta name=timeout content=forever>"), None);
        // `<metadata` (SVG) must not be treated as a `<meta` tag.
        assert_eq!(
            parse_meta_timeout_kind("<metadata name=timeout content=long>"),
            None
        );
    }

    #[test]
    fn discovery_skips_upstream_non_test_dirs() {
        // KYVELIX-W240A: upstream WPT (tools/manifest/sourcefile.py
        // `in_non_test_dir`) never treats these locations as tests. The
        // runner used to discover `tools/templates/*.sub.html` Jinja2
        // templates (they reference testharness.js) and then fail them with
        // "zero sub-tests" — 37 spurious failures in fetch/metadata (W239A).
        let dir = std::env::temp_dir().join(format!("wpt-w240a-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("wpt");
        let harness = "<script src=\"/resources/testharness.js\"></script>";
        let write = |rel: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, harness).unwrap();
        };
        // Real tests — must be discovered.
        write("fetch/metadata/element-img.sub.html");
        write("dom/nodes/normal.html");
        write("css/cssom/real.html");
        // Non-test locations — must NOT be discovered.
        write("fetch/metadata/tools/templates/fetch.sub.html"); // Jinja2 template
        write("fetch/metadata/tools/templates/element-img.sub.html");
        write("fetch/metadata/resources/helper.html");
        write("fetch/metadata/support/helper.html");
        write("dom/nodes/tools/gen.sub.html");
        write("common/root-common.html");
        write("css/common/css-common.html");
        write("css21/archive/old.html");
        write("css/CSS2/archive/old.html");

        let mut config = WptConfig::default();
        config.wpt_root = root.clone();
        config.subsets = vec![
            "fetch".to_string(),
            "dom".to_string(),
            "css".to_string(),
            "css21".to_string(),
            "common".to_string(),
        ];
        let runner = WptRunner::new(config);
        let mut paths: Vec<String> = runner
            .discover_tests()
            .unwrap()
            .into_iter()
            .map(|t| t.path)
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            vec![
                "css/cssom/real.html".to_string(),
                "dom/nodes/normal.html".to_string(),
                "fetch/metadata/element-img.sub.html".to_string(),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_variants_splits_every_variant_meta() {
        let dir = std::env::temp_dir().join(format!("wpt-variant-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // KYVELIX-W200A: EVERY variant meta splits — no subsetTestByKey /
        // html5lib-runner gating. ?include= without subsetTestByKey (the
        // idlharness / a-element shape) now splits too.
        std::fs::write(
            dir.join("t.html"),
            "<meta name=\"variant\" content=\"?include=none\">\n<meta name=\"variant\" content=\"?include=contents\">",
        )
        .unwrap();
        assert_eq!(
            WptRunner::discover_variants(&dir, "t.html"),
            vec!["?include=none".to_string(), "?include=contents".to_string()]
        );
        // ?include= but NO subsetTestByKey (idlharness/a-element) → split now.
        std::fs::write(dir.join("t2.html"), "<meta name=\"variant\" content=\"?include=none\">").unwrap();
        assert_eq!(
            WptRunner::discover_variants(&dir, "t2.html"),
            vec!["?include=none".to_string()]
        );
        // ?file= WITHOUT the html5lib runner scripts → split now.
        std::fs::write(dir.join("t3.html"), "<meta name=\"variant\" content=\"?file=adoption01\">").unwrap();
        assert_eq!(
            WptRunner::discover_variants(&dir, "t3.html"),
            vec!["?file=adoption01".to_string()]
        );
        // html5lib runner page (resources/test.js + data-run-type) → ?file= split.
        std::fs::write(
            dir.join("t4.html"),
            "<meta name=\"variant\" content=\"?file=tests1\">\n<meta name=\"variant\" content=\"?file=tests2 | ?file=tests3\">\n<script src=\"resources/test.js\" data-run-type=\"url\"></script>",
        )
        .unwrap();
        assert_eq!(
            WptRunner::discover_variants(&dir, "t4.html"),
            vec![
                "?file=tests1".to_string(),
                "?file=tests2".to_string(),
                "?file=tests3".to_string()
            ]
        );
        // KYVELIX-W200A: a page mixing ?file= and ?include= splits BOTH —
        // the old html5lib gate dropped the non-?file= variant.
        std::fs::write(
            dir.join("t5.html"),
            "<meta name=\"variant\" content=\"?include=x\">\n<script src=\"resources/test.js\" data-run-type=\"write\"></script>",
        )
        .unwrap();
        assert_eq!(
            WptRunner::discover_variants(&dir, "t5.html"),
            vec!["?include=x".to_string()]
        );
        // KYVELIX-W200A: the innertext-with-white-spaces.html shape — 12
        // ?white-space= metas, no subsetTestByKey, no html5lib runner.
        std::fs::write(
            dir.join("t6.html"),
            "<meta name=\"variant\" content=\"?white-space=normal\">\n<meta name=\"variant\" content=\"?white-space=pre\">\n<meta name=\"variant\" content=\"?white-space=pre-wrap&contenteditable=true\">",
        )
        .unwrap();
        assert_eq!(
            WptRunner::discover_variants(&dir, "t6.html"),
            vec![
                "?white-space=normal".to_string(),
                "?white-space=pre".to_string(),
                "?white-space=pre-wrap&contenteditable=true".to_string()
            ]
        );
        // KYVELIX-W200A: the handler-count.html shape — bare ?document/
        // ?window/?element variants.
        std::fs::write(
            dir.join("t7.html"),
            "<meta name=\"variant\" content=\"?document\">\n<meta name=\"variant\" content=\"?window\">\n<meta name=\"variant\" content=\"?element\">",
        )
        .unwrap();
        assert_eq!(
            WptRunner::discover_variants(&dir, "t7.html"),
            vec!["?document".to_string(), "?window".to_string(), "?element".to_string()]
        );
        // KYVELIX-W200A: regex alternation INSIDE a query is never split —
        // the piece after each `|` is a bare token, not `?`.
        std::fs::write(
            dir.join("t8.html"),
            "<meta name=\"variant\" content=\"?exclude=(file|javascript|mailto)\">",
        )
        .unwrap();
        assert_eq!(
            WptRunner::discover_variants(&dir, "t8.html"),
            vec!["?exclude=(file|javascript|mailto)".to_string()]
        );
        std::fs::write(
            dir.join("t9.html"),
            "<meta name=\"variant\" content=\"?include=(Document|Window)\">",
        )
        .unwrap();
        assert_eq!(
            WptRunner::discover_variants(&dir, "t9.html"),
            vec!["?include=(Document|Window)".to_string()]
        );
        std::fs::write(
            dir.join("t10.html"),
            "<meta name=\"variant\" content=\"?exclude=(Document|Window|HTML.+)\">",
        )
        .unwrap();
        assert_eq!(
            WptRunner::discover_variants(&dir, "t10.html"),
            vec!["?exclude=(Document|Window|HTML.+)".to_string()]
        );
        // A regex group followed by a real `|`-joined query still splits at
        // the right seam only.
        std::fs::write(
            dir.join("t11.html"),
            "<meta name=\"variant\" content=\"?exclude=(a|b) | ?include=c\">",
        )
        .unwrap();
        assert_eq!(
            WptRunner::discover_variants(&dir, "t11.html"),
            vec!["?exclude=(a|b)".to_string(), "?include=c".to_string()]
        );
        // Duplicate metas load once (first wins).
        std::fs::write(
            dir.join("t12.html"),
            "<meta name=\"variant\" content=\"?top\">\n<meta name=\"variant\" content=\"?top\">",
        )
        .unwrap();
        assert_eq!(
            WptRunner::discover_variants(&dir, "t12.html"),
            vec!["?top".to_string()]
        );
        // No variant meta at all → empty (single plain load).
        std::fs::write(dir.join("t13.html"), "<meta name=\"viewport\" content=\"width=device-width\">").unwrap();
        assert!(WptRunner::discover_variants(&dir, "t13.html").is_empty());
        // .js files → never split.
        assert!(WptRunner::discover_variants(&dir, "t.any.js").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn split_variant_content_splits_only_at_query_seams() {
        // Single query — no `|` at all.
        assert_eq!(split_variant_content("?white-space=pre"), vec!["?white-space=pre"]);
        // Synthetic `|`-joined list (with and without surrounding spaces).
        assert_eq!(
            split_variant_content("?a=1 | ?b=2"),
            vec!["?a=1".to_string(), "?b=2".to_string()]
        );
        assert_eq!(
            split_variant_content("?a=1|?b=2"),
            vec!["?a=1".to_string(), "?b=2".to_string()]
        );
        // Regex alternation inside the query — untouched.
        assert_eq!(
            split_variant_content("?exclude=(file|javascript|mailto)"),
            vec!["?exclude=(file|javascript|mailto)".to_string()]
        );
        assert_eq!(
            split_variant_content("?exclude=(Document|Window|HTML.+)"),
            vec!["?exclude=(Document|Window|HTML.+)".to_string()]
        );
        // Regex group + real seam: only the `?`-prefixed piece splits off.
        assert_eq!(
            split_variant_content("?exclude=(a|b) | ?include=c"),
            vec!["?exclude=(a|b)".to_string(), "?include=c".to_string()]
        );
        // Empty / whitespace-only content yields nothing.
        assert!(split_variant_content("").is_empty());
        assert!(split_variant_content("   ").is_empty());
    }

    // =================================================================
    // KYVELIX-W200A: adaptive harness-poll budget
    // =================================================================

    #[test]
    fn harness_poll_budget_scales_with_pending_subtests() {
        // No pending work → the unchanged 45 s base.
        assert_eq!(harness_poll_budget_ms(0), HARNESS_POLL_TIMEOUT_MS);
        // A handful of pending subtests stays on the base budget: 10 × 150 ms
        // = 1.5 s is far below 45 s, so prompt pages are unaffected.
        assert_eq!(harness_poll_budget_ms(10), HARNESS_POLL_TIMEOUT_MS);
        // 400 pending × 150 ms = 60 s > 45 s base → scaled up.
        assert_eq!(harness_poll_budget_ms(400), 60_000);
        // url/failure.html's ~1191 pending subtests → 178.65 s, under the cap.
        assert_eq!(harness_poll_budget_ms(1191), 178_650);
        // Pathological counts clamp to the hard cap, never unbounded.
        assert_eq!(harness_poll_budget_ms(10_000), HARNESS_MAX_BUDGET_MS);
        assert_eq!(harness_poll_budget_ms(u64::MAX), HARNESS_MAX_BUDGET_MS);
        // The leash on a single poll must exceed the longest measured
        // legitimate synchronous burst (~160 s, url/failure.html) with
        // headroom, or such a page is cut off mid-read.
        assert!(HARNESS_POLL_LEASH_MS >= 200_000);
    }

    #[test]
    fn harness_window_restarts_only_for_busy_reads() {
        // A prompt poll (the page is idle but still working) must NOT restart
        // the window — otherwise a page that answers every poll yet never
        // completes would poll forever.
        assert!(!harness_window_restarts(0));
        assert!(!harness_window_restarts(200));
        assert!(!harness_window_restarts(HARNESS_BUSY_READ_MS));
        // A read longer than the busy threshold means the page held the JS
        // lane (synchronous subtest burst): that time is progress, so the
        // window restarts. This is the url/failure.html case — its first
        // poll read took 191 s.
        assert!(harness_window_restarts(HARNESS_BUSY_READ_MS + 1));
        assert!(harness_window_restarts(191_054));
        // The threshold must sit far above a healthy poll (milliseconds) yet
        // far below a legitimate burst (~160 s), so the two never collide.
        assert!(HARNESS_BUSY_READ_MS > 1_000);
        assert!(HARNESS_BUSY_READ_MS < 60_000);
    }

    // =================================================================
    // KYVELIX-W108A: --skip-done MERGE semantics
    // =================================================================

    fn res(test: &str, status: TestStatus, ms: u64) -> WptResult {
        WptResult {
            test: test.to_string(),
            status,
            duration_ms: ms,
            message: None,
        }
    }

    /// A unique temp dir per test (tests share --test-threads=1, but distinct
    /// names keep a leftover dir from a killed run from poisoning the next).
    fn w108a_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("wpt-w108a-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_json(path: &Path, value: &serde_json::Value) {
        std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
    }

    /// A runner whose results/baseline/expectations all live in `dir`.
    fn runner_in(dir: &Path, skip_done: bool) -> WptRunner {
        let mut config = WptConfig::default();
        config.wpt_root = dir.join("wpt");
        config.expectations_path = dir.join("expectations.json");
        config.baseline_path = dir.join("baseline.json");
        config.results_path = Some(dir.join("results.json"));
        config.skip_done = skip_done;
        WptRunner::new(config)
    }

    /// THE regression: a resume must not discard the prior results file.
    ///
    /// Prior run recorded 3 tests; the resumed run re-runs only `b.html`
    /// (Fail→Pass) and adds `d.html`. The written file must hold all four
    /// with the updated status for `b.html` — not just the two new entries.
    #[test]
    fn skip_done_merges_prior_results_instead_of_overwriting() {
        let dir = w108a_dir("merge");
        let results_path = dir.join("results.json");
        write_json(
            &results_path,
            &serde_json::json!([
                {"test": "a.html", "status": "Pass", "duration_ms": 12, "message": null},
                {"test": "b.html", "status": "Fail", "duration_ms": 30, "message": "boom"},
                {"test": "c.html", "status": "KnownFail", "duration_ms": 7, "message": null}
            ]),
        );

        let mut runner = runner_in(&dir, true);
        // Resume seeds the in-memory set from the file.
        let carried = runner.merge_prior_results();
        assert_eq!(carried, 3, "all three prior entries are carried forward");
        assert_eq!(runner.results.len(), 3);

        // b.html is re-run and now passes; d.html is new.
        runner.record_result(res("b.html", TestStatus::Pass, 21));
        runner.record_result(res("d.html", TestStatus::Fail, 5));
        assert_eq!(runner.results.len(), 4, "no duplicate key for b.html");

        runner.save_results().unwrap();

        let written = WptRunner::load_results(&results_path);
        let by_test: HashMap<&str, &WptResult> =
            written.iter().map(|r| (r.test.as_str(), r)).collect();
        assert_eq!(written.len(), 4, "the union is written, not an overwrite");
        assert_eq!(by_test["a.html"].status, TestStatus::Pass, "a.html kept");
        assert_eq!(by_test["b.html"].status, TestStatus::Pass, "b.html updated");
        assert_eq!(by_test["c.html"].status, TestStatus::KnownFail, "c.html kept");
        assert_eq!(by_test["d.html"].status, TestStatus::Fail, "d.html added");
        // Stable, first-seen order → diffable across resumes.
        let order: Vec<&str> = written.iter().map(|r| r.test.as_str()).collect();
        assert_eq!(order, vec!["a.html", "b.html", "c.html", "d.html"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Without --skip-done there is nothing to merge: a full run starts from
    /// an empty set and legitimately overwrites the file.
    #[test]
    fn no_skip_done_means_no_merge() {
        let dir = w108a_dir("nomerge");
        write_json(
            &dir.join("results.json"),
            &serde_json::json!([{"test": "a.html", "status": "Pass", "duration_ms": 1, "message": null}]),
        );
        let mut runner = runner_in(&dir, false);
        assert_eq!(runner.merge_prior_results(), 0);
        assert!(runner.results.is_empty(), "a full run starts clean");
        runner.record_result(res("z.html", TestStatus::Pass, 1));
        runner.save_results().unwrap();
        let written = WptRunner::load_results(&dir.join("results.json"));
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].test, "z.html");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dedupe_results_keeps_last_and_first_seen_order() {
        let merged = WptRunner::dedupe_results(vec![
            res("a", TestStatus::Fail, 1),
            res("b", TestStatus::Pass, 2),
            res("a", TestStatus::Pass, 3),
            res("c", TestStatus::Skip, 4),
        ]);
        let order: Vec<&str> = merged.iter().map(|r| r.test.as_str()).collect();
        assert_eq!(order, vec!["a", "b", "c"]);
        assert_eq!(merged[0].status, TestStatus::Pass, "last write wins");
        assert_eq!(merged[0].duration_ms, 3);
    }

    #[test]
    fn load_results_tolerates_missing_and_malformed_files() {
        let dir = w108a_dir("tolerant");
        // Missing → empty (first run).
        assert!(WptRunner::load_results(&dir.join("nope.json")).is_empty());
        // Malformed (truncated by a kill) → empty, never a hard error.
        let bad = dir.join("bad.json");
        std::fs::write(&bad, "[{\"test\": \"a.html\", \"stat").unwrap();
        assert!(WptRunner::load_results(&bad).is_empty());
        // Duplicate keys collapse.
        let dup = dir.join("dup.json");
        write_json(
            &dup,
            &serde_json::json!([
                {"test": "a.html", "status": "Fail", "duration_ms": 1, "message": null},
                {"test": "a.html", "status": "Pass", "duration_ms": 2, "message": null}
            ]),
        );
        let loaded = WptRunner::load_results(&dup);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].status, TestStatus::Pass);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // =================================================================
    // KYVELIX-W108A: --check-expectations lint
    // =================================================================

    #[test]
    fn reason_blames_missing_fixture_gates_on_keywords() {
        assert!(reason_blames_missing_fixture(
            "needs vendored /resources/idlharness.js — not served by the fixture server"
        ));
        assert!(reason_blames_missing_fixture("missing /common/dummy.xml (404)"));
        assert!(reason_blames_missing_fixture(
            "/visual-viewport/viewport_support.js is absent"
        ));
        // A real engine gap with no fixture claim → never linted.
        assert!(!reason_blames_missing_fixture(
            "flexbox gap distribution not implemented"
        ));
        assert!(!reason_blames_missing_fixture(""));
    }

    #[test]
    fn strip_quoted_spans_removes_code_and_prose_quotes() {
        // Each quote char and each char inside the span becomes one space.
        assert_eq!(strip_quoted_spans("a 'b' c"), "a    c");
        assert_eq!(strip_quoted_spans("loads as 404 \"Not Found\""), "loads as 404   ");
        // Unterminated quote swallows the rest (fail-safe: nothing is linted).
        assert_eq!(strip_quoted_spans("x 'y"), "x  ");
    }

    #[test]
    fn fixture_paths_in_reason_extracts_corpus_paths_only() {
        // The 7 idlharness entries.
        assert_eq!(
            fixture_paths_in_reason(
                "needs vendored /resources/idlharness.js + WebIDL object infrastructure — not served by the fixture server"
            ),
            vec!["resources/idlharness.js".to_string()]
        );
        // Document-createElementNS: two /common/ shims.
        assert_eq!(
            fixture_paths_in_reason(
                "Blocked on missing vendored WPT fixtures /common/dummy.xml and /common/dummy.xhtml (the /common/ directory is absent from third_party/wpt); iframes load as 404 \"Not Found\""
            ),
            vec!["common/dummy.xml".to_string(), "common/dummy.xhtml".to_string()]
        );
        // render-blocking: a path relative to the test's own directory.
        assert_eq!(
            fixture_paths_in_reason(
                "needs support/test-render-blocking.js (not vendored) + WPT ?pipe=trickle delayed-response semantics (fixture server unsupported)"
            ),
            vec!["support/test-render-blocking.js".to_string()]
        );
        // A quoted fetch() path is code, not a fixture claim → ignored.
        assert!(fixture_paths_in_reason(
            "the Fetch API is not implemented, so the script throws on fetch('/html/infrastructure/urls/terminology-0/resources/echo-referrer-text.py')"
        )
        .is_empty());
        // Prose with no path, and bare filenames with no directory.
        assert!(fixture_paths_in_reason("idlharness.js is missing").is_empty());
        assert!(fixture_paths_in_reason("?pipe=trickle unsupported").is_empty());
        // Deduplicated.
        assert_eq!(
            fixture_paths_in_reason("/common/dummy.xml then /common/dummy.xml again"),
            vec!["common/dummy.xml".to_string()]
        );
    }

    #[test]
    fn glob_match_handles_star_and_question() {
        assert!(glob_match("*.idl", "dom.idl"));
        assert!(glob_match("*.idl", "a.b.idl"));
        assert!(!glob_match("*.idl", "dom.js"));
        assert!(glob_match("dom.?dl", "dom.idl"));
        assert!(!glob_match("dom.?dl", "dom.idlx"));
        assert!(glob_match("testharness*.js", "testharness.js"));
        assert!(glob_match("*", "anything"));
        assert!(!glob_match("a*", "b"));
    }

    #[test]
    fn glob_matches_expands_idl_glob_against_a_temp_corpus() {
        let dir = w108a_dir("glob");
        let root = dir.join("wpt");
        std::fs::create_dir_all(root.join("interfaces")).unwrap();
        std::fs::write(root.join("interfaces/dom.idl"), "interface DOM {}").unwrap();
        std::fs::write(root.join("interfaces/html.idl"), "interface HTML {}").unwrap();
        std::fs::write(root.join("interfaces/dom.js"), "// not idl").unwrap();
        let hits = glob_matches(&root, "interfaces/*.idl");
        assert_eq!(hits, vec!["interfaces/dom.idl", "interfaces/html.idl"]);
        assert!(glob_matches(&root, "nope/*.idl").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// End-to-end lint over a synthetic corpus: the stale entry is flagged,
    /// the genuinely-blocked one is not, and expectations.json is untouched.
    #[test]
    fn check_expectations_flags_stale_fixture_reasons_only() {
        let dir = w108a_dir("lint");
        let root = dir.join("wpt");
        std::fs::create_dir_all(root.join("resources")).unwrap();
        std::fs::create_dir_all(root.join("interfaces")).unwrap();
        std::fs::create_dir_all(root.join("dom")).unwrap();
        // The fixtures the stale reasons blame — now present. Note
        // `resources/WebIDLParser.js` is served from `interfaces/` by the
        // fixture server's alias route, exactly like the real corpus.
        std::fs::write(root.join("resources/idlharness.js"), "// idlharness").unwrap();
        std::fs::write(root.join("interfaces/WebIDLParser.js"), "// parser").unwrap();
        // The test files themselves (a real corpus has them; `gone.html` is
        // deliberately absent so the dead-entry check has something to find).
        std::fs::write(root.join("dom/t.html"), "<html></html>").unwrap();
        std::fs::write(root.join("dom/idlharness.any.js"), "// META: script=/resources/idlharness.js").unwrap();
        std::fs::create_dir_all(root.join("dom/observable/tentative")).unwrap();
        std::fs::write(root.join("dom/observable/tentative/idlharness.html"), "<html></html>").unwrap();
        std::fs::write(root.join("dom/render.html"), "<html></html>").unwrap();

        let expectations_path = dir.join("expectations.json");
        let before = serde_json::json!([
            {"test": "dom/idlharness.any.js", "expected": "KnownFail",
             "reason": "needs vendored /resources/idlharness.js — not served by the fixture server (zero sub-tests)"},
            {"test": "dom/observable/tentative/idlharness.html", "expected": "KnownFail",
             "reason": "needs vendored /resources/idlharness.js + /resources/WebIDLParser.js — not served by the fixture server"},
            {"test": "dom/t.html", "expected": "KnownFail",
             "reason": "flexbox gap distribution not implemented"},
            {"test": "dom/render.html", "expected": "KnownFail",
             "reason": "needs support/test-render-blocking.js (not vendored) + ?pipe=trickle unsupported"},
            {"test": "dom/gone.html", "expected": "KnownFail",
             "reason": "entry left behind after the corpus was pruned"}
        ]);
        write_json(&expectations_path, &before);

        let runner = runner_in(&dir, false);
        let lint = runner.check_expectations();

        // Only the two idlharness entries are stale; the flexbox one blames
        // no fixture, and support/test-render-blocking.js is still absent.
        let flagged: Vec<&str> = lint.flagged.iter().map(|s| s.test.as_str()).collect();
        assert_eq!(
            flagged,
            vec!["dom/idlharness.any.js", "dom/observable/tentative/idlharness.html"]
        );
        assert_eq!(lint.total_entries, 5);
        assert!(!lint.is_clean());
        assert_eq!(lint.fully_stale().count(), 2, "nothing is still missing");
        assert_eq!(lint.partially_stale().count(), 0);

        let two = lint
            .flagged
            .iter()
            .find(|s| s.test == "dom/observable/tentative/idlharness.html")
            .unwrap();
        assert_eq!(
            two.now_served,
            vec!["resources/idlharness.js", "resources/WebIDLParser.js"]
        );
        assert!(two.still_missing.is_empty());
        assert_eq!(two.expected, TestStatus::KnownFail);

        // Dead entries: the test file is absent from the corpus.
        assert_eq!(lint.dead_tests, vec!["dom/gone.html"]);

        // READ-ONLY: expectations.json is byte-identical after the lint.
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&expectations_path).unwrap()).unwrap();
        assert_eq!(before, after);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A partly-stale reason (fixture arrived, engine gap remains) is reported
    /// as such rather than silently dropped or over-claimed.
    #[test]
    fn check_expectations_reports_partially_stale_reasons() {
        let dir = w108a_dir("partial");
        let root = dir.join("wpt");
        std::fs::create_dir_all(root.join("common")).unwrap();
        std::fs::create_dir_all(root.join("dom/nodes")).unwrap();
        std::fs::write(root.join("common/dummy.xml"), "<r/>").unwrap();
        std::fs::write(root.join("dom/nodes/t.html"), "<html></html>").unwrap();
        write_json(
            &dir.join("expectations.json"),
            &serde_json::json!([
                {"test": "dom/nodes/t.html", "expected": "KnownFail",
                 "reason": "/common/dummy.xml not vendored + support/test-render-blocking.js still absent"}
            ]),
        );
        let runner = runner_in(&dir, false);
        let lint = runner.check_expectations();
        assert_eq!(lint.flagged.len(), 1);
        let s = &lint.flagged[0];
        assert_eq!(s.now_served, vec!["common/dummy.xml"]);
        assert_eq!(s.still_missing, vec!["support/test-render-blocking.js"]);
        assert_eq!(lint.fully_stale().count(), 0);
        assert_eq!(lint.partially_stale().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An empty / missing expectations database lints clean.
    #[test]
    fn check_expectations_is_clean_when_database_is_empty() {
        let dir = w108a_dir("clean");
        let runner = runner_in(&dir, false);
        let lint = runner.check_expectations();
        assert!(lint.is_clean());
        assert_eq!(lint.total_entries, 0);
        assert!(lint.dead_tests.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // KYVELIX-W114A/W117A: the engine-resolution unit tests moved to
    // `crate::engine_resolve` — the shared path is tested where it lives
    // (also exercised by wpt_dat + bench_gate). The WptConfig-level flag
    // default stays here.

    /// The flag defaults to off: existing unpinned runs keep working.
    #[test]
    fn require_engine_env_defaults_off_in_config() {
        assert!(!WptConfig::default().require_engine_env);
    }

    /// KYVELIX-W131A: the address-space cap must actually be emitted, and a
    /// zero cap must emit nothing (an empty prefix keeps the `exec` line
    /// valid). A regression here silently disables the runaway guard.
    #[test]
    fn engine_vlimit_prefix_emits_or_omits_the_cap() {
        assert_eq!(engine_vlimit_prefix(4 * 1024 * 1024), "ulimit -v 4194304; ");
        assert_eq!(engine_vlimit_prefix(1), "ulimit -v 1; ");
        assert_eq!(engine_vlimit_prefix(0), "");
    }

    /// KYVELIX-W187A/W336A: the default must stay at 16 GiB. W184A measured
    /// ~6.8 MB of address space per live frame realm, so a ~105-iframe page
    /// (`dom/nodes/Document-characterSet-normalization-*.html`) legitimately
    /// needs ~1.06 GB and the old 1 GiB default killed the engine mid-test,
    /// surfacing only as a bare CDP socket reset. W187A re-measured the peak
    /// engine VSZ with the cap disabled: ~1.48 GB on a debug engine, ~0.80 GB
    /// on a release engine — so 1 GiB is genuinely too small for the debug
    /// case, and 4 GiB left ~2.7x headroom. W336A raised it to 16 GiB for the
    /// JSC 100-tab soak (~106 MB of address space per tab), so this
    /// assertion is the pin for both raises.
    #[test]
    fn engine_vlimit_default_is_sixteen_gib() {
        assert_eq!(DEFAULT_ENGINE_VLIMIT_KB, 16 * 1024 * 1024);
        // 16 GiB expressed in KiB, above both the old 1 GiB and 4 GiB
        // defaults and the measured ~1.06 GB frame-realm cost.
        assert_eq!(DEFAULT_ENGINE_VLIMIT_KB, 16_777_216);
        assert!(
            DEFAULT_ENGINE_VLIMIT_KB > 4_194_304,
            "the default must still clear the old 4 GiB default"
        );
        assert!(
            DEFAULT_ENGINE_VLIMIT_KB > 1_060_000,
            "the default must clear the measured ~1.06 GB frame-realm cost"
        );
    }

    /// KYVELIX-W187A: the env override must still win over the new default,
    /// in BOTH directions — a smaller value restores the old 1 GiB guard and
    /// `0` disables the cap entirely (empty `ulimit` prefix).
    ///
    /// This test mutates the process environment, so testkit must keep
    /// running with `-- --test-threads=1` (AGENTS.md). The caller's value is
    /// saved and restored so an outer `WPT_ENGINE_VLIMIT_KB` survives.
    #[test]
    fn engine_vlimit_env_override_beats_the_default() {
        const VAR: &str = "WPT_ENGINE_VLIMIT_KB";
        let saved = std::env::var(VAR).ok();

        // Explicit smaller value → the old 1 GiB guard, verbatim.
        std::env::set_var(VAR, "1048576");
        assert_eq!(engine_vlimit_kb(), 1024 * 1024);
        // Explicit larger value.
        std::env::set_var(VAR, "8388608");
        assert_eq!(engine_vlimit_kb(), 8 * 1024 * 1024);
        // 0 disables the cap: the prefix must be empty so the `exec` line
        // stays valid.
        std::env::set_var(VAR, "0");
        assert_eq!(engine_vlimit_kb(), 0);
        assert_eq!(engine_vlimit_prefix(engine_vlimit_kb()), "");
        // Unset → the 4 GiB default.
        std::env::remove_var(VAR);
        assert_eq!(engine_vlimit_kb(), DEFAULT_ENGINE_VLIMIT_KB);
        // Garbage / whitespace → default, never a panic and never a 0 cap
        // (an accidental 0 would silently drop the runaway guard).
        std::env::set_var(VAR, "  not-a-number  ");
        assert_eq!(engine_vlimit_kb(), DEFAULT_ENGINE_VLIMIT_KB);

        match saved {
            Some(v) => std::env::set_var(VAR, v),
            None => std::env::remove_var(VAR),
        }
    }

    /// KYVELIX-W189A: the spawn line this runner hands to `bash -c` is built by
    /// the shared `engine_exec_command`, so the `.dat` corpus runner's line is
    /// byte-identical by construction. Pin the exact bytes: a regression that
    /// re-hardcodes a cap in either runner shows up here or in `wpt_dat`'s
    /// parity test.
    #[test]
    fn engine_spawn_line_is_the_shared_one() {
        assert_eq!(
            engine_exec_command("/mnt/engines/kyvelix", 9443, DEFAULT_ENGINE_VLIMIT_KB),
            "ulimit -v 16777216; exec /mnt/engines/kyvelix --remote-debugging-port 9443"
        );
        // 0 → no cap at all, and the line stays a valid `exec` command.
        assert_eq!(
            engine_exec_command("/mnt/engines/kyvelix", 9443, 0),
            "exec /mnt/engines/kyvelix --remote-debugging-port 9443"
        );
    }
}

use serde_json::json;