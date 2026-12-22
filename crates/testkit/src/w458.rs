//! KYVELIX-W458A: deterministic jobs/sec benchmark + throughput attribution.
//!
//! A **job** is one tab navigation to a deterministic loopback fixture
//! (static / scripted / replay-like), followed by the W453A async readiness
//! contract (visible-text marker + timer/task/DOM quiescence) and one
//! structured extraction (`title`, `a[href]` count, FNV-1a of normalised body
//! text) over CDP. The benchmark supports:
//!
//! * a **tab pool** (`--conn-mode per-tab`, one CDP connection per tab, all
//!   tabs active concurrently, each tab reused across rounds) — the true
//!   throughput metric;
//! * a **single connection** (`--conn-mode single`, soak-style) — the
//!   sequential metric that reproduces the audit's 100-tab jobs/sec numbers;
//! * **new tab per job** (`--newtab`) — attach/enable/world-init/teardown
//!   attribution;
//! * **soak** (`--no-extract`) — open N tabs once and navigate each once
//!   (W451A soak wall definition).
//!
//! Reported per run: jobs/sec (run window and incl. setup), per-job latency
//! median/p95, phase breakdown (nav response / post-nav readiness / extract),
//! first-job vs steady-state (tab reuse), setup ms/tab, tree RSS/PSS (end and
//! peak), tree CPU ms and cores used, request/byte counts, and optional
//! engine `[perf] commit` marks for single-tab attribution.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::acceptance::{
    parse_structured_response, read_tree_cpu_ms, read_tree_mem, STRUCTURED_EXPR,
};
use crate::async_ready::{
    native_extract_structured_ok, try_native_ready_extract, wait_for_ready_js, NativeExtract,
    ReadinessContract,
};
use crate::harness::{
    median_f64, navigate_wait_load, parse_perf_commit, percentile_f64, CdpClient, EngineProcess,
};
use crate::readiness::ChromeProcess;
use crate::w425::SweepServer;

/// Deterministic fixtures live outside the repo.
pub const FIXTURE_ROOT: &str = "/tmp/opencode/w458a-fixtures";

/// Default fixture set: static (12 KB, no script), scripted (32 KB, timer
/// marker), replay-like (SSR/SPA shell + external JS/CSS).
pub const DEFAULT_FIXTURES: &[&str] = &["static", "scripted", "replay"];

/// Extra diagnostic fixture: 20 KB static (above the W431A 16 KiB native
/// fast-path gate).
pub const STATIC20_FIXTURE: &str = "static20";

pub fn marker_for(fixture: &str) -> &'static str {
    match fixture {
        "static" => "W458-STATIC-MARKER",
        "static20" => "W458-STATIC20-MARKER",
        "scripted" => "W458-SCRIPT-MARKER",
        "replay" => "W458-REPLAY-MARKER",
        _ => "W458-STATIC-MARKER",
    }
}

pub fn fixture_url(port: u16, fixture: &str) -> String {
    format!("http://127.0.0.1:{}/{}/index.html", port, fixture)
}

// ===========================================================================
// Deterministic fixture generation (pure builders + writer)
// ===========================================================================

fn rows_html(n: usize, prefix: &str) -> String {
    let mut s = String::with_capacity(n * 96);
    for i in 0..n {
        s.push_str(&format!(
            "<tr><td>{prefix}-{i}</td><td><a href=\"/{prefix}/{i}\">item {i}</a></td>\
             <td>deterministic payload row {i} lorem ipsum dolor sit amet consectetur</td></tr>\n"
        ));
    }
    s
}

fn static_html(marker: &str, rows: usize) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>W458 Static</title>\
<style>body{{font-family:sans-serif}}table{{border-collapse:collapse}}td{{padding:2px 6px}}</style>\
</head><body><h1 id=\"marker\">{marker}</h1><div id=\"main\"><table><tbody>\n{rows}\
</tbody></table></div></body></html>\n",
        marker = marker,
        rows = rows_html(rows, "static")
    )
}

fn scripted_html() -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>W458 Scripted</title>\
<style>body{{font-family:sans-serif}}td{{padding:2px 6px}}</style></head><body>\
<h1>W458 Scripted</h1><div id=\"out\">loading</div><div id=\"main\"><table><tbody>\n{rows}\
</tbody></table></div>\
<script src=\"app.js\"></script>\
<script>setTimeout(function(){{var o=document.getElementById('out');o.textContent='W458-'+'SCRIPT-MARKER';}},0);</script>\
</body></html>\n",
        rows = rows_html(300, "scripted")
    )
}

fn scripted_app_js() -> String {
    let mut s = String::from(
        "(function(){var d=document.getElementById('main');if(!d)return;for(var i=0;i<50;i++){var e=document.createElement('div');e.className='extra';e.textContent='extra-'+i;d.appendChild(e);}})();\n",
    );
    // Pad to ~2 KB deterministically.
    while s.len() < 2048 {
        s.push_str("/* w458 scripted app padding */\n");
    }
    s
}

fn replay_html() -> String {
    "<!doctype html><html><head><meta charset=\"utf-8\"><title>W458 Replay</title>\
<link rel=\"stylesheet\" href=\"styles.css\"></head><body>\
<div id=\"app\">loading</div><script src=\"app.js\"></script></body></html>\n"
        .to_string()
}

fn replay_app_js() -> String {
    let mut s = String::from(
        "(function(){function render(){var app=document.getElementById('app');if(!app)return;\
var items=[];for(var i=0;i<200;i++){items.push('<li class=\"item\"><a href=\"/replay/'+i+'\">replay item '+i+'</a> deterministic body text</li>');}\
app.innerHTML='<h1>W458-'+'REPLAY-MARKER</h1><ul>'+items.join('')+'</ul>';}\
if(document.readyState==='loading'){document.addEventListener('DOMContentLoaded',function(){setTimeout(render,0);});}else{setTimeout(render,0);}})();\n",
    );
    while s.len() < 40_000 {
        s.push_str("/* w458 replay app padding: deterministic bundle bytes */\n");
    }
    s
}

fn replay_css() -> String {
    let mut s = String::from("body{margin:0;font-family:sans-serif}li.item{padding:1px 4px}\n");
    let mut i = 0usize;
    while s.len() < 20_000 {
        s.push_str(&format!(".r{} {{ color: #{}; padding: {}px; }}\n", i, i % 10, i % 7));
        i += 1;
    }
    s
}

/// Pure fixture file list: `(relative path, contents)`.
pub fn fixture_files(name: &str) -> Vec<(String, String)> {
    match name {
        "static" => vec![("index.html".to_string(), static_html(marker_for("static"), 80))],
        "static20" => vec![("index.html".to_string(), static_html(marker_for("static20"), 140))],
        "scripted" => vec![
            ("index.html".to_string(), scripted_html()),
            ("app.js".to_string(), scripted_app_js()),
        ],
        "replay" => vec![
            ("index.html".to_string(), replay_html()),
            ("app.js".to_string(), replay_app_js()),
            ("styles.css".to_string(), replay_css()),
        ],
        _ => Vec::new(),
    }
}

/// Write all deterministic fixtures under `root` (overwrites).
pub fn ensure_fixtures(root: &Path) -> Result<()> {
    for name in ["static", "static20", "scripted", "replay"] {
        let dir = root.join(name);
        fs::create_dir_all(&dir).with_context(|| format!("mkdir {}", dir.display()))?;
        for (rel, body) in fixture_files(name) {
            let p = dir.join(&rel);
            fs::write(&p, body).with_context(|| format!("write {}", p.display()))?;
        }
    }
    Ok(())
}

// ===========================================================================
// Config / records
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    QuickJs,
    Jsc,
    Chrome,
}

impl TargetKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "quickjs" | "qjs" => Some(Self::QuickJs),
            "jsc" => Some(Self::Jsc),
            "chrome" => Some(Self::Chrome),
            _ => None,
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            Self::QuickJs => "quickjs",
            Self::Jsc => "jsc",
            Self::Chrome => "chrome",
        }
    }
    pub fn extra_args(self) -> Vec<&'static str> {
        match self {
            // Extraction default selects QuickJS without an explicit flag.
            Self::QuickJs => Vec::new(),
            Self::Jsc => vec!["--js-backend", "jsc"],
            Self::Chrome => Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub tabs: usize,
    pub jobs: Option<usize>,
    pub rounds: Option<usize>,
    pub duration_ms: Option<u64>,
    pub fixtures: Vec<String>,
    pub targets: Vec<TargetKind>,
    pub conn_mode: String,
    pub newtab: bool,
    pub no_extract: bool,
    pub engine: Option<String>,
    pub chrome: String,
    pub timeout: Duration,
    pub poll: Duration,
    pub quiet_ms: u64,
    pub grace_ms: u64,
    pub json_out: Option<String>,
    pub label: String,
    pub perf: bool,
    pub reclaim_off: bool,
    pub stderr_null: bool,
    pub native_fastpath: Option<String>,
    /// KYVELIX-W469A: native readiness + native extraction default path
    /// (script-free pages answer from the Rust arena; script pages fall back
    /// to the W453A JS contract). `--no-native-ready` / `--extract-mode js`
    /// restore the W458A JS-only path.
    pub native_ready: bool,
    pub extract_mode: String,
    pub extra_env: Vec<(String, String)>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            tabs: 100,
            jobs: None,
            rounds: None,
            duration_ms: None,
            fixtures: DEFAULT_FIXTURES.iter().map(|s| s.to_string()).collect(),
            targets: vec![TargetKind::QuickJs, TargetKind::Jsc, TargetKind::Chrome],
            conn_mode: "per-tab".to_string(),
            newtab: false,
            no_extract: false,
            engine: None,
            chrome: "/mnt/temp/chrome-for-testing/chrome-linux64/chrome".to_string(),
            timeout: Duration::from_secs(30),
            poll: Duration::from_millis(2),
            quiet_ms: 20,
            grace_ms: 1000,
            json_out: None,
            label: "w458".to_string(),
            perf: false,
            reclaim_off: false,
            stderr_null: false,
            native_fastpath: None,
            native_ready: true,
            extract_mode: "native".to_string(),
            extra_env: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PerfMarks {
    pub total_ms: f64,
    pub parse_ms: f64,
    pub js_load_ms: f64,
    pub dcl_pump_ms: f64,
    pub post_parse_ms: f64,
    pub html_bytes: usize,
    pub net_fetches: u64,
    pub net_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRec {
    pub target: String,
    pub tab: usize,
    pub job: usize,
    pub round: usize,
    pub fixture: String,
    pub nav_ms: f64,
    pub ready_ms: f64,
    pub post_nav_ready_ms: f64,
    pub extract_ms: f64,
    pub job_ms: f64,
    pub attach_ms: f64,
    pub close_ms: f64,
    pub checks: u32,
    pub found: bool,
    pub quiescent: bool,
    pub structured_ok: bool,
    /// KYVELIX-W469A: readiness satisfied by the native fast path.
    #[serde(default)]
    pub native_path: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perf: Option<PerfMarks>,
}

impl JobRec {
    pub fn ok(&self) -> bool {
        self.error.is_none() && self.found && self.structured_ok
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobStats {
    pub n: usize,
    pub ok: usize,
    pub failed: usize,
    pub job_med: f64,
    pub job_p95: f64,
    pub nav_med: f64,
    pub nav_p95: f64,
    pub ready_med: f64,
    pub ready_p95: f64,
    pub post_nav_ready_med: f64,
    pub post_nav_ready_p95: f64,
    pub extract_med: f64,
    pub extract_p95: f64,
    pub first_med: f64,
    pub first_p95: f64,
    pub steady_med: f64,
    pub steady_p95: f64,
    pub attach_med: f64,
    pub close_med: f64,
    pub checks_med: f64,
    pub native_path: usize,
}

pub fn summarize_jobs(jobs: &[JobRec]) -> JobStats {
    let mut st = JobStats::default();
    st.n = jobs.len();
    st.ok = jobs.iter().filter(|j| j.ok()).count();
    st.failed = st.n.saturating_sub(st.ok);
    let col = |f: &dyn Fn(&JobRec) -> f64| -> Vec<f64> { jobs.iter().map(f).collect() };
    let job = col(&|j| j.job_ms);
    let nav = col(&|j| j.nav_ms);
    let ready = col(&|j| j.ready_ms);
    let pnr = col(&|j| j.post_nav_ready_ms);
    let ext = col(&|j| j.extract_ms);
    let first: Vec<f64> = jobs.iter().filter(|j| j.round == 0).map(|j| j.job_ms).collect();
    let steady: Vec<f64> = jobs.iter().filter(|j| j.round > 0).map(|j| j.job_ms).collect();
    let attach = col(&|j| j.attach_ms);
    let close = col(&|j| j.close_ms);
    let checks = col(&|j| j.checks as f64);
    st.job_med = median_f64(&job);
    st.job_p95 = percentile_f64(&job, 95.0);
    st.nav_med = median_f64(&nav);
    st.nav_p95 = percentile_f64(&nav, 95.0);
    st.ready_med = median_f64(&ready);
    st.ready_p95 = percentile_f64(&ready, 95.0);
    st.post_nav_ready_med = median_f64(&pnr);
    st.post_nav_ready_p95 = percentile_f64(&pnr, 95.0);
    st.extract_med = median_f64(&ext);
    st.extract_p95 = percentile_f64(&ext, 95.0);
    st.first_med = median_f64(&first);
    st.first_p95 = percentile_f64(&first, 95.0);
    st.steady_med = median_f64(&steady);
    st.steady_p95 = percentile_f64(&steady, 95.0);
    st.attach_med = median_f64(&attach);
    st.close_med = median_f64(&close);
    st.checks_med = median_f64(&checks);
    st.native_path = jobs.iter().filter(|j| j.native_path).count();
    st
}

pub fn jobs_per_sec(jobs: usize, wall_ms: f64) -> f64 {
    if wall_ms <= 0.0 {
        0.0
    } else {
        jobs as f64 * 1000.0 / wall_ms
    }
}

pub fn cores_used(cpu_ms: f64, wall_ms: f64) -> f64 {
    if wall_ms <= 0.0 {
        0.0
    } else {
        cpu_ms / wall_ms
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunResult {
    pub label: String,
    pub target: String,
    pub tabs: usize,
    pub conn_mode: String,
    pub newtab: bool,
    pub no_extract: bool,
    pub jobs_requested: usize,
    pub jobs_completed: usize,
    pub jobs_failed: usize,
    pub fixtures: Vec<String>,
    pub boot_ms: f64,
    pub setup_ms: f64,
    pub setup_ms_per_tab: f64,
    pub run_wall_ms: f64,
    pub total_wall_ms: f64,
    pub jobs_per_sec: f64,
    pub jobs_per_sec_incl_setup: f64,
    pub stats: JobStats,
    pub rss_mb_end: f64,
    pub pss_mb_end: f64,
    pub rss_mb_peak: f64,
    pub pss_mb_peak: f64,
    pub cpu_ms: f64,
    pub setup_cpu_ms: f64,
    pub cores_used: f64,
    pub cpu_pct: f64,
    pub req_count: u64,
    pub req_bytes: u64,
    pub found: usize,
    pub quiescent: usize,
    pub structured_ok: usize,
    pub errors: usize,
    pub perf_med: Option<PerfMarks>,
    pub jobs: Vec<JobRec>,
}

// ===========================================================================
// Perf marks
// ===========================================================================

pub fn perf_marks_from_lines(lines: &[String]) -> Option<PerfMarks> {
    let commit = lines.iter().rev().find_map(|l| parse_perf_commit(l))?;
    let m = |name: &str| commit.mark_ms(name);
    let total = commit.total_ms;
    let dcl = m("dcl");
    Some(PerfMarks {
        total_ms: total,
        parse_ms: m("parse"),
        js_load_ms: (m("js_load") - m("prejs")).max(0.0),
        dcl_pump_ms: (dcl - m("scripts")).max(0.0),
        post_parse_ms: if dcl > 0.0 { (total - dcl).max(0.0) } else { 0.0 },
        html_bytes: commit.html_bytes,
        net_fetches: commit.net_fetches,
        net_ms: commit.net_ms,
    })
}

fn median_perf(jobs: &[JobRec]) -> Option<PerfMarks> {
    let ps: Vec<&PerfMarks> = jobs.iter().filter_map(|j| j.perf.as_ref()).collect();
    if ps.is_empty() {
        return None;
    }
    let med = |f: &dyn Fn(&PerfMarks) -> f64| median_f64(&ps.iter().map(|p| f(p)).collect::<Vec<_>>());
    Some(PerfMarks {
        total_ms: med(&|p| p.total_ms),
        parse_ms: med(&|p| p.parse_ms),
        js_load_ms: med(&|p| p.js_load_ms),
        dcl_pump_ms: med(&|p| p.dcl_pump_ms),
        post_parse_ms: med(&|p| p.post_parse_ms),
        html_bytes: ps[0].html_bytes,
        net_fetches: ps[0].net_fetches,
        net_ms: ps[0].net_ms,
    })
}

// ===========================================================================
// CDP helpers
// ===========================================================================

fn free_port() -> Result<u16> {
    let l = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let port = l.local_addr()?.port();
    drop(l);
    Ok(port)
}

async fn open_tab(
    cdp: &mut CdpClient,
    target: TargetKind,
) -> Result<(String, String)> {
    let target_id: String = cdp
        .call("Target.createTarget", json!({ "url": "about:blank" }), None)
        .await?
        .get("targetId")
        .and_then(|v| v.as_str())
        .context("Target.createTarget returned no targetId")?
        .to_string();
    let session: String = cdp
        .call(
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
            None,
        )
        .await?
        .get("sessionId")
        .and_then(|v| v.as_str())
        .context("Target.attachToTarget returned no sessionId")?
        .to_string();
    cdp.call("Runtime.enable", json!({}), Some(&session)).await?;
    cdp.call("Page.enable", json!({}), Some(&session)).await?;
    if target == TargetKind::Chrome {
        let _ = cdp.call("Network.enable", json!({}), Some(&session)).await;
        let _ = cdp
            .call(
                "Network.setCacheDisabled",
                json!({ "cacheDisabled": true }),
                Some(&session),
            )
            .await;
    }
    Ok((target_id, session))
}

struct JobSpec<'a> {
    target: TargetKind,
    tab: usize,
    job: usize,
    round: usize,
    fixture: &'a str,
    url: &'a str,
    marker: &'a str,
    contract: &'a ReadinessContract,
    timeout: Duration,
    no_extract: bool,
    native_ready: bool,
    extract_mode: &'a str,
}

async fn run_job(cdp: &mut CdpClient, session: &str, spec: &JobSpec<'_>) -> JobRec {
    let mut rec = JobRec {
        target: spec.target.key().to_string(),
        tab: spec.tab,
        job: spec.job,
        round: spec.round,
        fixture: spec.fixture.to_string(),
        nav_ms: 0.0,
        ready_ms: 0.0,
        post_nav_ready_ms: 0.0,
        extract_ms: 0.0,
        job_ms: 0.0,
        attach_ms: 0.0,
        close_ms: 0.0,
        checks: 0,
        found: false,
        quiescent: false,
        structured_ok: false,
        native_path: false,
        error: None,
        perf: None,
    };
    let nav_send = Instant::now();
    // KYVELIX-W469A: wait for the load event (works with both blocking and
    // W468A non-blocking Page.navigate).
    let nav_res = tokio::time::timeout(
        spec.timeout,
        navigate_wait_load(cdp, session, spec.url, spec.timeout),
    )
    .await
    .map(|r| r.map(|o| o.response));
    rec.nav_ms = nav_send.elapsed().as_secs_f64() * 1000.0;
    match nav_res {
        Err(_) => {
            rec.error = Some("Page.navigate timeout".to_string());
            rec.job_ms = nav_send.elapsed().as_secs_f64() * 1000.0;
            return rec;
        }
        Ok(Err(e)) => {
            rec.error = Some(format!("Page.navigate: {e:#}"));
            rec.job_ms = nav_send.elapsed().as_secs_f64() * 1000.0;
            return rec;
        }
        Ok(Ok(resp)) => {
            if let Some(err) = resp.get("errorText").and_then(Value::as_str) {
                rec.error = Some(format!("Page.navigate errorText: {err}"));
                rec.job_ms = nav_send.elapsed().as_secs_f64() * 1000.0;
                return rec;
            }
        }
    }
    if spec.no_extract {
        rec.found = true;
        rec.quiescent = true;
        rec.structured_ok = true;
        rec.job_ms = nav_send.elapsed().as_secs_f64() * 1000.0;
        return rec;
    }
    // KYVELIX-W469A: native readiness first (script-free pages answer from
    // the Rust arena with no Runtime.evaluate, so a deferred JS DOM is never
    // materialized); script pages / Chrome fall back to the W453A JS contract.
    let mut native_cached: Option<NativeExtract> = None;
    let use_native = spec.native_ready && spec.target != TargetKind::Chrome;
    if use_native {
        if let Some(nr) = try_native_ready_extract(cdp, session, spec.marker, nav_send).await {
            let outcome = nr.outcome;
            rec.ready_ms = outcome.ready_ms;
            rec.post_nav_ready_ms = (outcome.ready_ms - rec.nav_ms).max(0.0);
            rec.checks = outcome.checks;
            rec.found = outcome.found;
            rec.quiescent = outcome.quiescent;
            rec.native_path = true;
            native_cached = Some(nr.extract);
        }
    }
    if !rec.native_path {
        let outcome = wait_for_ready_js(cdp, session, spec.marker, nav_send, spec.contract).await;
        rec.ready_ms = outcome.ready_ms;
        rec.post_nav_ready_ms = (outcome.ready_ms - rec.nav_ms).max(0.0);
        rec.checks = outcome.checks;
        rec.found = outcome.found;
        rec.quiescent = outcome.quiescent;
    }
    let t_ext = Instant::now();
    // KYVELIX-W469A: native extraction only for native-fastpath pages
    // (script-free; cached readiness payload reused). Script pages fall back
    // to the JS-shim STRUCTURED_EXPR — native extraction there pays a mirror
    // sync (outerHTML serialize + reparse) per job, slower under pool load.
    let native_cached = if spec.extract_mode == "native" && spec.target != TargetKind::Chrome {
        native_cached.take()
    } else {
        None
    };
    if let Some(ext) = native_cached {
        rec.extract_ms = t_ext.elapsed().as_secs_f64() * 1000.0;
        rec.structured_ok = native_extract_structured_ok(&ext);
    } else {
        let ext_res = tokio::time::timeout(
            spec.timeout,
            cdp.call(
                "Runtime.evaluate",
                json!({ "expression": STRUCTURED_EXPR, "returnByValue": true }),
                Some(session),
            ),
        )
        .await;
        rec.extract_ms = t_ext.elapsed().as_secs_f64() * 1000.0;
        match ext_res {
            Err(_) => {
                rec.error = Some("extract timeout".to_string());
            }
            Ok(Err(e)) => {
                rec.error = Some(format!("extract: {e:#}"));
            }
            Ok(Ok(resp)) => {
                rec.structured_ok = parse_structured_response(&resp)
                    .map(|s| s.ready())
                    .unwrap_or(false);
            }
        }
    }
    rec.job_ms = nav_send.elapsed().as_secs_f64() * 1000.0;
    rec
}

// ===========================================================================
// Target spawn
// ===========================================================================

enum Spawned {
    Engine(EngineProcess),
    Chrome(ChromeProcess),
}

impl Spawned {
    fn pid(&self) -> u32 {
        match self {
            Self::Engine(p) => p.pid,
            Self::Chrome(p) => p.pid,
        }
    }
    fn ws_url(&self) -> &str {
        match self {
            Self::Engine(p) => &p.ws_url,
            Self::Chrome(p) => &p.ws_url,
        }
    }
    fn kill(&mut self) {
        match self {
            Self::Engine(p) => p.kill(),
            Self::Chrome(p) => p.kill(),
        }
    }
}

fn spawn_target(
    cfg: &Config,
    target: TargetKind,
    engine_bin: &str,
    port: u16,
) -> Result<Spawned> {
    match target {
        TargetKind::QuickJs | TargetKind::Jsc => {
            let mut envs: Vec<(String, String)> = vec![
                ("KYVELIX_EXTRACTION_MODE".to_string(), "1".to_string()),
            ];
            if cfg.perf {
                envs.push(("KYVELIX_PERF_TIMING".to_string(), "1".to_string()));
            }
            if cfg.reclaim_off {
                envs.push(("KYVELIX_RECLAIM_RSS_MB".to_string(), "999999".to_string()));
                envs.push(("KYVELIX_RECLAIM_HEAP_MB".to_string(), "999999".to_string()));
            }
            if let Some(nf) = &cfg.native_fastpath {
                envs.push(("KYVELIX_NATIVE_FASTPATH".to_string(), nf.clone()));
            }
            for (k, v) in &cfg.extra_env {
                envs.push((k.clone(), v.clone()));
            }
            let env_refs: Vec<(&str, &str)> = envs
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let unset = ["KYVELIX_BLOCK_VISUAL_RESOURCES", "KYVELIX_EXTRACTION_JSC"];
            let extra = target.extra_args();
            let proc = if cfg.stderr_null {
                EngineProcess::spawn_with_env_stderr_null(
                    engine_bin, port, &extra, &env_refs, &unset,
                )?
            } else {
                EngineProcess::spawn_with_env(engine_bin, port, &extra, &env_refs, &unset)?
            };
            Ok(Spawned::Engine(proc))
        }
        TargetKind::Chrome => {
            let profile: PathBuf = Path::new("/tmp/opencode")
                .join(format!("w458a-chrome-{}-{}", std::process::id(), port));
            let _ = fs::remove_dir_all(&profile);
            let extra = [
                "--disable-background-timer-throttling",
                "--disable-backgrounding-occluded-windows",
                "--disable-renderer-backgrounding",
                "--disable-ipc-flooding-protection",
                "--disable-dev-shm-usage",
            ];
            let proc = ChromeProcess::spawn_with_args(&cfg.chrome, port, &profile, &extra)?;
            Ok(Spawned::Chrome(proc))
        }
    }
}

// ===========================================================================
// Run one target
// ===========================================================================

pub async fn run_target(
    cfg: &Config,
    target: TargetKind,
    engine_bin: &str,
    server: &SweepServer,
) -> Result<RunResult> {
    let port = free_port()?;
    let t_spawn = Instant::now();
    let mut proc = spawn_target(cfg, target, engine_bin, port)?;
    let boot_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;
    let pid = proc.pid();
    let ws_url = proc.ws_url().to_string();

    let contract = ReadinessContract {
        timeout: cfg.timeout,
        poll: cfg.poll,
        quiet_ms: cfg.quiet_ms,
        quiesce_grace_ms: cfg.grace_ms,
        include_title: true,
        include_shadow: true,
        include_iframes: true,
    };

    let result = async {
        let t_setup = Instant::now();
        let mut single_cdp: Option<CdpClient> = None;
        let mut single_sessions: Vec<(String, String)> = Vec::new();
        let mut opened: Vec<(usize, CdpClient, String, String)> = Vec::new();

        if cfg.conn_mode == "single" {
            let mut cdp = CdpClient::connect(&ws_url).await?;
            cdp.set_timeouts(cfg.timeout, cfg.timeout + Duration::from_secs(5));
            for m in ["Runtime.enable", "Page.enable", "Log.enable"] {
                let _ = cdp.call(m, json!({}), None).await;
            }
            if !cfg.newtab {
                for tab in 0..cfg.tabs {
                    let (tid, sid) = open_tab(&mut cdp, target).await?;
                    single_sessions.push((tid, sid));
                    let _ = tab;
                }
            }
            single_cdp = Some(cdp);
        } else {
            let setups = (0..cfg.tabs).map(|tab| {
                let ws = ws_url.clone();
                async move {
                    let mut cdp = CdpClient::connect(&ws).await?;
                    cdp.set_timeouts(cfg.timeout, cfg.timeout + Duration::from_secs(5));
                    if cfg.newtab {
                        Ok::<(usize, CdpClient, String, String), anyhow::Error>((
                            tab,
                            cdp,
                            String::new(),
                            String::new(),
                        ))
                    } else {
                        let (tid, sid) = open_tab(&mut cdp, target).await?;
                        Ok((tab, cdp, tid, sid))
                    }
                }
            });
            let mut all = Vec::with_capacity(cfg.tabs);
            for r in join_all(setups).await {
                all.push(r?);
            }
            opened = all;
        }
        let setup_ms = t_setup.elapsed().as_secs_f64() * 1000.0;
        let setup_cpu_ms = read_tree_cpu_ms(pid);
        let mem_before = read_tree_mem(pid);
        let cpu_start = read_tree_cpu_ms(pid);
        server.reset();

        // Peak memory sampler.
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = stop.clone();
        let peak = Arc::new(Mutex::new((mem_before.rss_kb, mem_before.pss_kb)));
        let peak_t = peak.clone();
        let sampler = std::thread::spawn(move || {
            while !stop_t.load(Ordering::Relaxed) {
                let m = read_tree_mem(pid);
                if let Ok(mut g) = peak_t.lock() {
                    if m.rss_kb > g.0 {
                        g.0 = m.rss_kb;
                    }
                    if m.pss_kb > g.1 {
                        g.1 = m.pss_kb;
                    }
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        });

        let fixtures = cfg.fixtures.clone();
        let total_jobs = cfg
            .jobs
            .unwrap_or_else(|| cfg.tabs * cfg.rounds.unwrap_or(1));
        let deadline = cfg
            .duration_ms
            .map(|ms| Instant::now() + Duration::from_millis(ms));
        let run_start = Instant::now();
        let mut jobs: Vec<JobRec> = Vec::new();
        let mut perf_lines_seen: usize = 0;

        if cfg.conn_mode == "single" {
            let mut cdp = single_cdp.take().context("single cdp missing")?;
            let mut rounds = vec![0usize; cfg.tabs];
            let mut idx = 0usize;
            loop {
                if let Some(dl) = deadline {
                    if Instant::now() >= dl {
                        break;
                    }
                } else if idx >= total_jobs {
                    break;
                }
                let tab = idx % cfg.tabs;
                let round = rounds[tab];
                rounds[tab] += 1;
                let fixture = fixtures[(tab + round) % fixtures.len()].clone();
                let url = fixture_url(server.port, &fixture);
                let marker = marker_for(&fixture);
                let mut attach_ms = 0.0;
                let mut close_ms = 0.0;
                let (tid, sid) = if cfg.newtab {
                    let t0 = Instant::now();
                    let (tid, sid) = open_tab(&mut cdp, target).await?;
                    attach_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    (tid, sid)
                } else {
                    single_sessions[tab].clone()
                };
                let spec = JobSpec {
                    target,
                    tab,
                    job: idx,
                    round,
                    fixture: &fixture,
                    url: &url,
                    marker,
                    contract: &contract,
                    timeout: cfg.timeout,
                    no_extract: cfg.no_extract,
                    native_ready: cfg.native_ready,
                    extract_mode: &cfg.extract_mode,
                };
                let mut rec = run_job(&mut cdp, &sid, &spec).await;
                rec.attach_ms = attach_ms;
                if cfg.newtab {
                    let t0 = Instant::now();
                    let _ = cdp
                        .call("Target.closeTarget", json!({ "targetId": tid }), None)
                        .await;
                    close_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    rec.close_ms = close_ms;
                }
                if cfg.perf && target != TargetKind::Chrome {
                    if let Spawned::Engine(p) = &proc {
                        let lines = p.perf_lines();
                        if lines.len() > perf_lines_seen {
                            let new_lines = &lines[perf_lines_seen..];
                            rec.perf = perf_marks_from_lines(new_lines);
                            perf_lines_seen = lines.len();
                        }
                    }
                }
                jobs.push(rec);
                idx += 1;
            }
        } else {
            let next_job = Arc::new(AtomicUsize::new(0));
            let runs = opened.into_iter().map(|(tab, mut cdp, _tid, sid)| {
                let fixtures = fixtures.clone();
                let contract = contract;
                let next_job = next_job.clone();
                async move {
                    let mut out = Vec::new();
                    let mut round = 0usize;
                    loop {
                        let idx = if let Some(dl) = deadline {
                            if Instant::now() >= dl {
                                break;
                            }
                            next_job.fetch_add(1, Ordering::Relaxed)
                        } else {
                            let i = next_job.fetch_add(1, Ordering::Relaxed);
                            if i >= total_jobs {
                                break;
                            }
                            i
                        };
                        let fixture = fixtures[(tab + round) % fixtures.len()].clone();
                        let url = fixture_url(server.port, &fixture);
                        let marker = marker_for(&fixture);
                        let mut attach_ms = 0.0;
                        let mut close_ms = 0.0;
                        let (tid, sid) = if cfg.newtab {
                            let t0 = Instant::now();
                            let (tid, sid) = open_tab(&mut cdp, target).await?;
                            attach_ms = t0.elapsed().as_secs_f64() * 1000.0;
                            (tid, sid)
                        } else {
                            (String::new(), sid.clone())
                        };
                        let spec = JobSpec {
                            target,
                            tab,
                            job: idx,
                            round,
                            fixture: &fixture,
                            url: &url,
                            marker,
                            contract: &contract,
                            timeout: cfg.timeout,
                            no_extract: cfg.no_extract,
                            native_ready: cfg.native_ready,
                            extract_mode: &cfg.extract_mode,
                        };
                        let mut rec = run_job(&mut cdp, &sid, &spec).await;
                        rec.attach_ms = attach_ms;
                        if cfg.newtab {
                            let t0 = Instant::now();
                            let _ = cdp
                                .call("Target.closeTarget", json!({ "targetId": tid }), None)
                                .await;
                            close_ms = t0.elapsed().as_secs_f64() * 1000.0;
                            rec.close_ms = close_ms;
                        }
                        out.push(rec);
                        round += 1;
                    }
                    Ok::<Vec<JobRec>, anyhow::Error>(out)
                }
            });
            for batch in join_all(runs).await {
                jobs.extend(batch?);
            }
        }
        let run_wall_ms = run_start.elapsed().as_secs_f64() * 1000.0;
        stop.store(true, Ordering::Relaxed);
        let _ = sampler.join();
        let cpu_end = read_tree_cpu_ms(pid);
        let mem_end = read_tree_mem(pid);
        let (mut peak_rss, mut peak_pss) = *peak.lock().unwrap();
        peak_rss = peak_rss.max(mem_end.rss_kb);
        peak_pss = peak_pss.max(mem_end.pss_kb);
        let reqs = server.snapshot();
        let req_count = reqs.len() as u64;
        let req_bytes: u64 = reqs.iter().map(|r| r.bytes).sum();

        let stats = summarize_jobs(&jobs);
        let completed = jobs.iter().filter(|j| j.ok()).count();
        let failed = jobs.len().saturating_sub(completed);
        let total_wall_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;
        let cpu_ms = (cpu_end - cpu_start).max(0.0);
        let cores = cores_used(cpu_ms, run_wall_ms);
        let perf_med = median_perf(&jobs);
        let found = jobs.iter().filter(|j| j.found).count();
        let quiescent = jobs.iter().filter(|j| j.quiescent).count();
        let structured_ok = jobs.iter().filter(|j| j.structured_ok).count();
        let errors = jobs.iter().filter(|j| j.error.is_some()).count();

        Ok::<RunResult, anyhow::Error>(RunResult {
            label: cfg.label.clone(),
            target: target.key().to_string(),
            tabs: cfg.tabs,
            conn_mode: cfg.conn_mode.clone(),
            newtab: cfg.newtab,
            no_extract: cfg.no_extract,
            jobs_requested: total_jobs,
            jobs_completed: completed,
            jobs_failed: failed,
            fixtures: cfg.fixtures.clone(),
            boot_ms,
            setup_ms,
            setup_ms_per_tab: setup_ms / cfg.tabs.max(1) as f64,
            run_wall_ms,
            total_wall_ms,
            jobs_per_sec: jobs_per_sec(completed, run_wall_ms),
            jobs_per_sec_incl_setup: jobs_per_sec(completed, total_wall_ms),
            stats,
            rss_mb_end: mem_end.rss_kb as f64 / 1024.0,
            pss_mb_end: mem_end.pss_kb as f64 / 1024.0,
            rss_mb_peak: peak_rss as f64 / 1024.0,
            pss_mb_peak: peak_pss as f64 / 1024.0,
            cpu_ms,
            setup_cpu_ms,
            cores_used: cores,
            cpu_pct: cores * 100.0,
            req_count,
            req_bytes,
            found,
            quiescent,
            structured_ok,
            errors,
            perf_med,
            jobs,
        })
    }
    .await;

    proc.kill();
    result
}

// ===========================================================================
// Rendering
// ===========================================================================

pub fn render_run_line(r: &RunResult) -> String {
    format!(
        "[w458] {:<7} tabs={:<3} conn={:<7} newtab={} jobs={:<4} ok={:<4} | setup {:>7.1}ms ({:.1}/tab) run {:>8.1}ms | jobs/s {:>6.2} (incl {:>6.2}) | job med/p95 {:>7.1}/{:>7.1} nav {:>6.1} ready {:>6.1} ext {:>5.1} | PSS {:.1}/{:.1}MB | CPU {:>7.1}ms ({:.2} cores) | native {}/{} | req {} / {}B",
        r.target,
        r.tabs,
        r.conn_mode,
        if r.newtab { "Y" } else { "N" },
        r.jobs_completed,
        r.jobs_failed,
        r.setup_ms,
        r.setup_ms_per_tab,
        r.run_wall_ms,
        r.jobs_per_sec,
        r.jobs_per_sec_incl_setup,
        r.stats.job_med,
        r.stats.job_p95,
        r.stats.nav_med,
        r.stats.ready_med,
        r.stats.extract_med,
        r.pss_mb_end,
        r.pss_mb_peak,
        r.cpu_ms,
        r.cores_used,
        r.stats.native_path,
        r.jobs_completed,
        r.req_count,
        r.req_bytes,
    )
}

pub fn render_table(results: &[RunResult]) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "{:<7} {:>4} {:<7} {:>4} {:>5} {:>8} {:>8} {:>8} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>6}\n",
        "target", "tabs", "conn", "jobs", "ok", "run_ms", "jobs/s", "incl/s", "job_med", "job_p95",
        "nav_med", "rdy_med", "ext_med", "first", "steady", "PSS_end", "PSS_pk", "cores"
    ));
    for r in results {
        s.push_str(&format!(
            "{:<7} {:>4} {:<7} {:>4} {:>5} {:>8.1} {:>8.2} {:>8.2} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>6.2}\n",
            r.target,
            r.tabs,
            r.conn_mode,
            r.jobs_completed,
            r.jobs_failed,
            r.run_wall_ms,
            r.jobs_per_sec,
            r.jobs_per_sec_incl_setup,
            r.stats.job_med,
            r.stats.job_p95,
            r.stats.nav_med,
            r.stats.ready_med,
            r.stats.extract_med,
            r.stats.first_med,
            r.stats.steady_med,
            r.pss_mb_end,
            r.pss_mb_peak,
            r.cores_used,
        ));
    }
    s
}

pub fn render_breakdown_table(results: &[RunResult]) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "{:<7} {:>4} {:<7} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8}\n",
        "target", "tabs", "conn", "setup/t", "nav_med", "nav_p95", "rdy_med", "rdy_p95",
        "ext_med", "job_med", "job_p95", "first", "steady"
    ));
    for r in results {
        s.push_str(&format!(
            "{:<7} {:>4} {:<7} {:>8.1} {:>8.1} {:>8.1} {:>8.1} {:>8.1} {:>8.1} {:>8.1} {:>8.1} {:>8.1} {:>8.1}\n",
            r.target,
            r.tabs,
            r.conn_mode,
            r.setup_ms_per_tab,
            r.stats.nav_med,
            r.stats.nav_p95,
            r.stats.post_nav_ready_med,
            r.stats.post_nav_ready_p95,
            r.stats.extract_med,
            r.stats.job_med,
            r.stats.job_p95,
            r.stats.first_med,
            r.stats.steady_med,
        ));
    }
    s
}

pub fn render_perf_table(results: &[RunResult]) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "{:<7} {:>4} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8}\n",
        "target", "tabs", "commit", "parse", "js_load", "dcl_pump", "post", "html_B", "net_ms"
    ));
    for r in results {
        if let Some(p) = &r.perf_med {
            s.push_str(&format!(
                "{:<7} {:>4} {:>8.1} {:>8.1} {:>8.1} {:>8.1} {:>8.1} {:>8} {:>8}\n",
                r.target, r.tabs, p.total_ms, p.parse_ms, p.js_load_ms, p.dcl_pump_ms,
                p.post_parse_ms, p.html_bytes, p.net_ms
            ));
        }
    }
    s
}

// ===========================================================================
// Unit tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixtures_are_deterministic_and_contain_markers() {
        let st = fixture_files("static");
        assert_eq!(st.len(), 1);
        let html = &st[0].1;
        assert!(html.contains("W458-STATIC-MARKER"));
        assert!(html.len() < 16 * 1024, "static must stay below fastpath gate: {}", html.len());
        assert!(!html.contains("<script"));

        let s20 = fixture_files("static20");
        assert!(s20[0].1.len() >= 16 * 1024);
        assert!(s20[0].1.contains("W458-STATIC20-MARKER"));

        let sc = fixture_files("scripted");
        assert_eq!(sc.len(), 2);
        assert!(sc[0].1.contains("setTimeout"));
        assert!(sc[0].1.contains("'W458-'+'SCRIPT-MARKER'"));
        assert!(!sc[0].1.contains("W458-SCRIPT-MARKER"));
        assert!(sc[1].1.len() >= 2048);

        let rp = fixture_files("replay");
        assert_eq!(rp.len(), 3);
        assert!(rp[0].1.contains("styles.css"));
        assert!(rp[0].1.contains("app.js"));
        assert!(rp[1].1.len() >= 40_000);
        assert!(rp[1].1.contains("W458-'+'REPLAY-MARKER"));
        assert!(rp[2].1.len() >= 20_000);
    }

    #[test]
    fn fixture_url_and_markers_are_stable() {
        assert_eq!(fixture_url(1234, "static"), "http://127.0.0.1:1234/static/index.html");
        assert_eq!(marker_for("scripted"), "W458-SCRIPT-MARKER");
        assert_eq!(marker_for("replay"), "W458-REPLAY-MARKER");
        assert_eq!(marker_for("static20"), "W458-STATIC20-MARKER");
    }

    fn job(tab: usize, round: usize, job_ms: f64, ok: bool) -> JobRec {
        JobRec {
            target: "quickjs".to_string(),
            tab,
            job: tab + round * 10,
            round,
            fixture: "static".to_string(),
            nav_ms: job_ms * 0.5,
            ready_ms: job_ms * 0.8,
            post_nav_ready_ms: job_ms * 0.3,
            extract_ms: job_ms * 0.1,
            job_ms,
            attach_ms: 0.0,
            close_ms: 0.0,
            checks: 1,
            found: ok,
            quiescent: ok,
            structured_ok: ok,
            native_path: false,
            error: if ok { None } else { Some("boom".to_string()) },
            perf: None,
        }
    }

    #[test]
    fn summarize_jobs_splits_first_and_steady() {
        let jobs = vec![
            job(0, 0, 100.0, true),
            job(1, 0, 200.0, true),
            job(0, 1, 50.0, true),
            job(1, 1, 60.0, false),
        ];
        let st = summarize_jobs(&jobs);
        assert_eq!(st.n, 4);
        assert_eq!(st.ok, 3);
        assert_eq!(st.failed, 1);
        assert!((st.first_med - 150.0).abs() < 1e-9);
        assert!((st.steady_med - 55.0).abs() < 1e-9);
        assert!((st.job_med - 80.0).abs() < 1e-9);
        assert!(st.job_p95 >= st.job_med);
    }

    #[test]
    fn jobs_per_sec_and_cores_formulas() {
        assert_eq!(jobs_per_sec(0, 1000.0), 0.0);
        assert_eq!(jobs_per_sec(10, 0.0), 0.0);
        assert!((jobs_per_sec(100, 35_300.0) - 2.83286).abs() < 0.01);
        assert!((cores_used(2000.0, 1000.0) - 2.0).abs() < 1e-9);
        assert_eq!(cores_used(10.0, 0.0), 0.0);
    }

    #[test]
    fn perf_marks_parse_commit_line() {
        let line = "[perf] commit url=http://x/ html=12000B total=100.0ms parse=5.0ms/10.0MB prejs=10.0ms/10.0MB js_load=40.0ms/10.0MB scripts=50.0ms/10.0MB dcl=60.0ms/10.0MB net=2fetches/3ms".to_string();
        let p = perf_marks_from_lines(&[line]).unwrap();
        assert!((p.total_ms - 100.0).abs() < 1e-9);
        assert!((p.parse_ms - 5.0).abs() < 1e-9);
        assert!((p.js_load_ms - 30.0).abs() < 1e-9);
        assert!((p.dcl_pump_ms - 10.0).abs() < 1e-9);
        assert!((p.post_parse_ms - 40.0).abs() < 1e-9);
        assert_eq!(p.html_bytes, 12000);
        assert_eq!(p.net_fetches, 2);
    }

    #[test]
    fn render_table_has_header_and_row() {
        let r = RunResult {
            label: "t".to_string(),
            target: "quickjs".to_string(),
            tabs: 100,
            conn_mode: "per-tab".to_string(),
            newtab: false,
            no_extract: false,
            jobs_requested: 100,
            jobs_completed: 100,
            jobs_failed: 0,
            fixtures: vec!["static".to_string()],
            boot_ms: 1.0,
            setup_ms: 100.0,
            setup_ms_per_tab: 1.0,
            run_wall_ms: 1000.0,
            total_wall_ms: 1100.0,
            jobs_per_sec: 100.0,
            jobs_per_sec_incl_setup: 90.9,
            stats: JobStats { job_med: 10.0, ..Default::default() },
            rss_mb_end: 10.0,
            pss_mb_end: 9.0,
            rss_mb_peak: 11.0,
            pss_mb_peak: 10.0,
            cpu_ms: 500.0,
            setup_cpu_ms: 10.0,
            cores_used: 0.5,
            cpu_pct: 50.0,
            req_count: 1,
            req_bytes: 100,
            found: 100,
            quiescent: 100,
            structured_ok: 100,
            errors: 0,
            perf_med: None,
            jobs: Vec::new(),
        };
        let t = render_table(&[r.clone()]);
        assert!(t.contains("jobs/s"));
        assert!(t.contains("quickjs"));
        assert!(t.contains("100.00"));
        let b = render_breakdown_table(&[r]);
        assert!(b.contains("setup/t"));
    }
}
