//! KYVELIX-W464A: per-job CPU/time attribution for the 100-tab jobs/sec gap.
//!
//! One **job** = navigate a deterministic loopback fixture (static / scripted
//! / replay) over CDP, wait for the W453A readiness contract, then run one
//! structured extraction. This harness runs a single tab sequentially (tab
//! reuse, optional `--newtab`) and reads `/proc/<pid>/stat` CPU counters
//! around every phase so each job is attributed in both wall ms and CPU ms:
//!
//! * attach/enable (setup per tab, or per job with `--newtab`)
//! * navigate (Page.navigate RTT; for QuickJS includes doc fetch + parse/load
//!   + commit; engine `[perf] commit` marks split doc fetch / parse / js_load
//!   / dcl_pump / post; Chrome Network/Page events split fetch / parse-load)
//! * readiness wait (probe install eval, combined checks, poll sleep/quiet)
//! * extraction eval (JS `STRUCTURED_EXPR` or native `Kyvelix.extract`)
//! * CDP JSON (harness-side serialize/parse accounting)
//! * teardown (Target.closeTarget)
//!
//! It also supports stderr modes (`pipe` / `null` / `file`) with line/byte
//! counts for precise debug-`eprintln!` cost attribution, and a deferred
//! fast-path probe (`Kyvelix.extract` `deferred_js_dom`) to show whether the
//! readiness `Runtime.evaluate` materializes a deferred native-fastpath DOM.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::acceptance::{parse_structured_response, read_tree_cpu_ms, STRUCTURED_EXPR};
use crate::async_ready::{
    combined_readiness_expr, combined_readiness_with_probe_expr, evaluate_readiness,
    native_extract_structured_ok, parse_readiness_state, try_native_ready_extract,
    NativeExtract, ReadyDecision, ReadinessContract, INSTALL_MUTATION_PROBE_EXPR,
};
use crate::harness::{
    median_f64, navigate_wait_load, parse_perf_commit, CdpClient, CdpJsonStats, EngineProcess,
    StderrMode,
};
use crate::readiness::ChromeProcess;
use crate::w425::SweepServer;
use crate::w458::{fixture_url, marker_for, TargetKind};

pub const DEFAULT_FIXTURES: &[&str] = &["static", "scripted", "replay"];

#[derive(Debug, Clone)]
pub struct Config {
    pub fixtures: Vec<String>,
    pub targets: Vec<TargetKind>,
    pub jobs: usize,
    pub warmup: usize,
    pub stderr_mode: String,
    pub native_fastpath: Option<String>,
    pub newtab: bool,
    pub skip_ready: bool,
    pub extract_mode: String,
    pub probe_deferred: bool,
    pub merge_probe: bool,
    pub native_ready: bool,
    pub perf: bool,
    pub timeout: Duration,
    pub poll: Duration,
    pub quiet_ms: u64,
    pub grace_ms: u64,
    pub engine: Option<String>,
    pub chrome: String,
    pub json_out: Option<String>,
    pub label: String,
    pub extra_env: Vec<(String, String)>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            fixtures: DEFAULT_FIXTURES.iter().map(|s| s.to_string()).collect(),
            targets: vec![TargetKind::QuickJs, TargetKind::Chrome],
            jobs: 30,
            warmup: 2,
            stderr_mode: "pipe".to_string(),
            native_fastpath: None,
            newtab: false,
            skip_ready: false,
            // KYVELIX-W469A: native readiness + native extraction are the
            // default path; JS remains the fallback for script pages and the
            // explicit `--extract-mode js` / `--no-native-ready` opt-outs.
            extract_mode: "native".to_string(),
            probe_deferred: false,
            merge_probe: false,
            native_ready: true,
            perf: true,
            timeout: Duration::from_secs(30),
            poll: Duration::from_millis(2),
            quiet_ms: 20,
            grace_ms: 1000,
            engine: None,
            chrome: "/mnt/temp/chrome-for-testing/chrome-linux64/chrome".to_string(),
            json_out: None,
            label: "w464".to_string(),
            extra_env: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobRec {
    pub target: String,
    pub fixture: String,
    pub job: usize,
    pub round: usize,
    pub nav_ms: f64,
    pub nav_cpu_ms: f64,
    pub nav_resp_ms: f64,
    pub doc_fetch_ms: f64,
    pub parse_ms: f64,
    pub js_load_ms: f64,
    pub dcl_pump_ms: f64,
    pub post_parse_ms: f64,
    pub perf_total_ms: f64,
    pub perf_net_ms: f64,
    pub ready_ms: f64,
    pub ready_cpu_ms: f64,
    pub probe_ms: f64,
    pub probe_cpu_ms: f64,
    pub checks: u32,
    pub checks_eval_ms: f64,
    pub checks_eval_cpu_ms: f64,
    pub checks_sleep_ms: f64,
    pub first_check_ms: f64,
    pub predicate_ms: f64,
    pub extract_ms: f64,
    pub extract_cpu_ms: f64,
    pub cdp_json_ms: f64,
    pub cdp_json_ser_ms: f64,
    pub cdp_json_parse_ms: f64,
    pub cdp_tx_bytes: u64,
    pub cdp_rx_bytes: u64,
    pub cdp_messages: u64,
    pub job_ms: f64,
    pub job_cpu_ms: f64,
    pub attach_ms: f64,
    pub attach_cpu_ms: f64,
    pub close_ms: f64,
    pub close_cpu_ms: f64,
    pub found: bool,
    pub quiescent: bool,
    pub structured_ok: bool,
    pub deferred_before: Option<bool>,
    pub deferred_after: Option<bool>,
    /// KYVELIX-W469A: readiness was satisfied by the native fast path
    /// (`Kyvelix.extract`, no `Runtime.evaluate`).
    #[serde(default)]
    pub native_path: bool,
    pub error: Option<String>,
}

impl JobRec {
    pub fn ok(&self) -> bool {
        self.error.is_none() && self.structured_ok
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PhaseStats {
    pub n: usize,
    pub ok: usize,
    pub failed: usize,
    pub job_med: f64,
    pub job_p95: f64,
    pub job_cpu_avg: f64,
    pub nav_med: f64,
    pub nav_p95: f64,
    pub nav_cpu_avg: f64,
    pub nav_resp_med: f64,
    pub doc_fetch_med: f64,
    pub parse_med: f64,
    pub js_load_med: f64,
    pub dcl_pump_med: f64,
    pub post_parse_med: f64,
    pub perf_total_med: f64,
    pub ready_med: f64,
    pub ready_p95: f64,
    pub ready_cpu_avg: f64,
    pub probe_med: f64,
    pub probe_cpu_avg: f64,
    pub checks_med: f64,
    pub checks_eval_med: f64,
    pub checks_eval_cpu_avg: f64,
    pub checks_sleep_med: f64,
    pub first_check_med: f64,
    pub predicate_med: f64,
    pub extract_med: f64,
    pub extract_p95: f64,
    pub extract_cpu_avg: f64,
    pub cdp_json_med: f64,
    pub cdp_json_avg: f64,
    pub cdp_json_ser_avg: f64,
    pub cdp_json_parse_avg: f64,
    pub cdp_tx_avg: f64,
    pub cdp_rx_avg: f64,
    pub cdp_msgs_avg: f64,
    pub attach_med: f64,
    pub attach_cpu_avg: f64,
    pub close_med: f64,
    pub close_cpu_avg: f64,
    pub setup_ms: f64,
    pub setup_cpu_ms: f64,
    pub setup_ms_per_tab: f64,
    pub teardown_ms: f64,
    pub teardown_cpu_ms: f64,
    pub stderr_lines: u64,
    pub stderr_bytes: u64,
    pub stderr_lines_per_job: f64,
    pub stderr_bytes_per_job: f64,
    pub deferred_before_true: usize,
    pub deferred_after_true: usize,
    pub native_path: usize,
    pub found: usize,
    pub quiescent: usize,
    pub structured_ok: usize,
    pub errors: usize,
    pub run_wall_ms: f64,
    pub jobs_per_sec: f64,
    pub cpu_ms: f64,
    pub cores_used: f64,
    pub pss_mb_end: f64,
    pub pss_mb_peak: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunResult {
    pub label: String,
    pub target: String,
    pub fixture: String,
    pub jobs_requested: usize,
    pub jobs_completed: usize,
    pub jobs_failed: usize,
    pub stderr_mode: String,
    pub native_fastpath: Option<String>,
    pub newtab: bool,
    pub skip_ready: bool,
    pub extract_mode: String,
    pub probe_deferred: bool,
    pub boot_ms: f64,
    pub stats: PhaseStats,
    pub stderr_prefix_counts: Vec<(String, u64)>,
    pub jobs: Vec<JobRec>,
}

fn avg(v: &[f64]) -> f64 {
    if v.is_empty() {
        0.0
    } else {
        v.iter().sum::<f64>() / v.len() as f64
    }
}

pub fn summarize(jobs: &[JobRec], setup_ms: f64, setup_cpu_ms: f64, teardown_ms: f64, teardown_cpu_ms: f64, stderr_lines: u64, stderr_bytes: u64, run_wall_ms: f64, cpu_ms: f64, pss_end: f64, pss_peak: f64) -> PhaseStats {
    let mut st = PhaseStats::default();
    st.n = jobs.len();
    st.ok = jobs.iter().filter(|j| j.ok()).count();
    st.failed = st.n.saturating_sub(st.ok);
    let col = |f: &dyn Fn(&JobRec) -> f64| -> Vec<f64> { jobs.iter().map(f).collect() };
    let job = col(&|j| j.job_ms);
    let nav = col(&|j| j.nav_ms);
    let ready = col(&|j| j.ready_ms);
    let ext = col(&|j| j.extract_ms);
    st.job_med = median_f64(&job);
    st.job_p95 = crate::harness::percentile_f64(&job, 95.0);
    st.job_cpu_avg = avg(&col(&|j| j.job_cpu_ms));
    st.nav_med = median_f64(&nav);
    st.nav_p95 = crate::harness::percentile_f64(&nav, 95.0);
    st.nav_cpu_avg = avg(&col(&|j| j.nav_cpu_ms));
    st.nav_resp_med = median_f64(&col(&|j| j.nav_resp_ms));
    st.doc_fetch_med = median_f64(&col(&|j| j.doc_fetch_ms));
    st.parse_med = median_f64(&col(&|j| j.parse_ms));
    st.js_load_med = median_f64(&col(&|j| j.js_load_ms));
    st.dcl_pump_med = median_f64(&col(&|j| j.dcl_pump_ms));
    st.post_parse_med = median_f64(&col(&|j| j.post_parse_ms));
    st.perf_total_med = median_f64(&col(&|j| j.perf_total_ms));
    st.ready_med = median_f64(&ready);
    st.ready_p95 = crate::harness::percentile_f64(&ready, 95.0);
    st.ready_cpu_avg = avg(&col(&|j| j.ready_cpu_ms));
    st.probe_med = median_f64(&col(&|j| j.probe_ms));
    st.probe_cpu_avg = avg(&col(&|j| j.probe_cpu_ms));
    st.checks_med = median_f64(&col(&|j| j.checks as f64));
    st.checks_eval_med = median_f64(&col(&|j| j.checks_eval_ms));
    st.checks_eval_cpu_avg = avg(&col(&|j| j.checks_eval_cpu_ms));
    st.checks_sleep_med = median_f64(&col(&|j| j.checks_sleep_ms));
    st.first_check_med = median_f64(&col(&|j| j.first_check_ms));
    st.predicate_med = median_f64(&col(&|j| j.predicate_ms));
    st.extract_med = median_f64(&ext);
    st.extract_p95 = crate::harness::percentile_f64(&ext, 95.0);
    st.extract_cpu_avg = avg(&col(&|j| j.extract_cpu_ms));
    st.cdp_json_med = median_f64(&col(&|j| j.cdp_json_ms));
    st.cdp_json_avg = avg(&col(&|j| j.cdp_json_ms));
    st.cdp_json_ser_avg = avg(&col(&|j| j.cdp_json_ser_ms));
    st.cdp_json_parse_avg = avg(&col(&|j| j.cdp_json_parse_ms));
    st.cdp_tx_avg = avg(&col(&|j| j.cdp_tx_bytes as f64));
    st.cdp_rx_avg = avg(&col(&|j| j.cdp_rx_bytes as f64));
    st.cdp_msgs_avg = avg(&col(&|j| j.cdp_messages as f64));
    st.attach_med = median_f64(&col(&|j| j.attach_ms));
    st.attach_cpu_avg = avg(&col(&|j| j.attach_cpu_ms));
    st.close_med = median_f64(&col(&|j| j.close_ms));
    st.close_cpu_avg = avg(&col(&|j| j.close_cpu_ms));
    st.setup_ms = setup_ms;
    st.setup_cpu_ms = setup_cpu_ms;
    st.setup_ms_per_tab = setup_ms;
    st.teardown_ms = teardown_ms;
    st.teardown_cpu_ms = teardown_cpu_ms;
    st.stderr_lines = stderr_lines;
    st.stderr_bytes = stderr_bytes;
    st.stderr_lines_per_job = if st.n > 0 { stderr_lines as f64 / st.n as f64 } else { 0.0 };
    st.stderr_bytes_per_job = if st.n > 0 { stderr_bytes as f64 / st.n as f64 } else { 0.0 };
    st.deferred_before_true = jobs.iter().filter(|j| j.deferred_before == Some(true)).count();
    st.deferred_after_true = jobs.iter().filter(|j| j.deferred_after == Some(true)).count();
    st.native_path = jobs.iter().filter(|j| j.native_path).count();
    st.found = jobs.iter().filter(|j| j.found).count();
    st.quiescent = jobs.iter().filter(|j| j.quiescent).count();
    st.structured_ok = jobs.iter().filter(|j| j.structured_ok).count();
    st.errors = jobs.iter().filter(|j| j.error.is_some()).count();
    st.run_wall_ms = run_wall_ms;
    st.jobs_per_sec = if run_wall_ms > 0.0 { st.ok as f64 * 1000.0 / run_wall_ms } else { 0.0 };
    st.cpu_ms = cpu_ms;
    st.cores_used = if run_wall_ms > 0.0 { cpu_ms / run_wall_ms } else { 0.0 };
    st.pss_mb_end = pss_end;
    st.pss_mb_peak = pss_peak;
    st
}

// ===========================================================================
// Spawn / CDP helpers
// ===========================================================================

fn free_port() -> Result<u16> {
    let l = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let port = l.local_addr()?.port();
    drop(l);
    Ok(port)
}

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
            let mut envs: Vec<(String, String)> =
                vec![("KYVELIX_EXTRACTION_MODE".to_string(), "1".to_string())];
            if cfg.perf {
                envs.push(("KYVELIX_PERF_TIMING".to_string(), "1".to_string()));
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
            let mode = match cfg.stderr_mode.as_str() {
                "null" => StderrMode::Null,
                "file" => {
                    let p = PathBuf::from(format!(
                        "/tmp/opencode/w464a-stderr-{}-{}.log",
                        std::process::id(),
                        port
                    ));
                    let _ = fs::remove_file(&p);
                    StderrMode::File(p)
                }
                _ => StderrMode::Pipe,
            };
            let proc = EngineProcess::spawn_with_env_stderr_mode(
                engine_bin, port, &extra, &env_refs, &unset, mode,
            )?;
            Ok(Spawned::Engine(proc))
        }
        TargetKind::Chrome => {
            let profile: PathBuf = Path::new("/tmp/opencode")
                .join(format!("w464a-chrome-{}-{}", std::process::id(), port));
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

async fn open_tab(cdp: &mut CdpClient, target: TargetKind) -> Result<(String, String)> {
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

#[derive(Debug, Clone, Default)]
struct TimedReady {
    found: bool,
    quiescent: bool,
    ready_ms: f64,
    ready_cpu_ms: f64,
    probe_ms: f64,
    probe_cpu_ms: f64,
    checks: u32,
    checks_eval_ms: f64,
    checks_eval_cpu_ms: f64,
    checks_sleep_ms: f64,
    first_check_ms: f64,
    predicate_ms: f64,
}

async fn wait_for_ready_timed(
    cdp: &mut CdpClient,
    session: &str,
    marker: &str,
    nav_send: Instant,
    contract: &ReadinessContract,
    pid: u32,
    merge_probe: bool,
) -> TimedReady {
    let mut out = TimedReady::default();
    let cpu_all0 = read_tree_cpu_ms(pid);
    if !merge_probe {
        let t_probe = Instant::now();
        let cpu_probe0 = read_tree_cpu_ms(pid);
        let _ = cdp
            .call(
                "Runtime.evaluate",
                json!({ "expression": INSTALL_MUTATION_PROBE_EXPR, "returnByValue": true }),
                Some(session),
            )
            .await;
        out.probe_ms = t_probe.elapsed().as_secs_f64() * 1000.0;
        out.probe_cpu_ms = (read_tree_cpu_ms(pid) - cpu_probe0).max(0.0);
    }
    let first_expr = if merge_probe {
        combined_readiness_with_probe_expr(marker, contract)
    } else {
        combined_readiness_expr(marker, contract)
    };
    let expr = combined_readiness_expr(marker, contract);
    let deadline = Instant::now() + contract.timeout;
    let mut last = None;
    let mut first_pred_ms: Option<f64> = None;
    loop {
        out.checks = out.checks.saturating_add(1);
        let elapsed_ms = nav_send.elapsed().as_secs_f64() * 1000.0;
        let t_eval = Instant::now();
        let cpu_eval0 = read_tree_cpu_ms(pid);
        let use_expr = if out.checks == 1 { &first_expr } else { &expr };
        let resp = cdp
            .call(
                "Runtime.evaluate",
                json!({ "expression": use_expr, "returnByValue": true }),
                Some(session),
            )
            .await;
        let eval_ms = t_eval.elapsed().as_secs_f64() * 1000.0;
        out.checks_eval_ms += eval_ms;
        out.checks_eval_cpu_ms += (read_tree_cpu_ms(pid) - cpu_eval0).max(0.0);
        if out.checks == 1 {
            out.first_check_ms = elapsed_ms;
        }
        if let Ok(resp) = resp {
            if let Some(state) = parse_readiness_state(&resp) {
                last = Some(state);
                if state.pred && first_pred_ms.is_none() {
                    first_pred_ms = Some(elapsed_ms);
                }
                let since_pred = first_pred_ms.map(|t| elapsed_ms - t);
                match evaluate_readiness(&state, elapsed_ms, since_pred, contract) {
                    ReadyDecision::Ready => {
                        out.found = true;
                        out.quiescent = true;
                        out.ready_ms = elapsed_ms;
                        out.predicate_ms = first_pred_ms.unwrap_or(elapsed_ms);
                        out.ready_cpu_ms = (read_tree_cpu_ms(pid) - cpu_all0).max(0.0);
                        return out;
                    }
                    ReadyDecision::GraceExpired => {
                        out.found = true;
                        out.quiescent = false;
                        out.ready_ms = elapsed_ms;
                        out.predicate_ms = first_pred_ms.unwrap_or(elapsed_ms);
                        out.ready_cpu_ms = (read_tree_cpu_ms(pid) - cpu_all0).max(0.0);
                        return out;
                    }
                    ReadyDecision::Timeout => {
                        out.found = false;
                        out.quiescent = false;
                        out.ready_ms = elapsed_ms;
                        out.predicate_ms = 0.0;
                        out.ready_cpu_ms = (read_tree_cpu_ms(pid) - cpu_all0).max(0.0);
                        return out;
                    }
                    ReadyDecision::WaitQuiesce | ReadyDecision::WaitPredicate => {}
                }
            }
        }
        let now = Instant::now();
        if now >= deadline {
            let elapsed_ms = nav_send.elapsed().as_secs_f64() * 1000.0;
            out.found = last.map(|s| s.pred).unwrap_or(false);
            out.quiescent = false;
            out.ready_ms = elapsed_ms;
            out.predicate_ms = first_pred_ms.unwrap_or(0.0);
            out.ready_cpu_ms = (read_tree_cpu_ms(pid) - cpu_all0).max(0.0);
            return out;
        }
        let remaining = deadline.saturating_duration_since(now);
        let t_sleep = Instant::now();
        tokio::time::sleep(contract.poll.min(remaining)).await;
        out.checks_sleep_ms += t_sleep.elapsed().as_secs_f64() * 1000.0;
    }
}

fn parse_deferred(resp: &Value) -> Option<bool> {
    resp.get("deferred_js_dom").and_then(Value::as_bool)
}

fn parse_native_extract(resp: &Value, marker: &str) -> (bool, bool) {
    let ok = resp.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let title = resp.get("title").and_then(Value::as_str).unwrap_or("");
    let text = resp.get("text").and_then(Value::as_str).unwrap_or("");
    let structured_ok = ok && !title.is_empty() && !text.is_empty();
    let found = text.contains(marker) || title.contains(marker);
    (structured_ok, found)
}

fn chrome_event_breakdown(events: &[crate::harness::BurstEvent]) -> (f64, f64, f64) {
    let mut req = None;
    let mut resp = None;
    let mut dcl = None;
    let mut load = None;
    for ev in events {
        match ev.method() {
            "Network.requestWillBeSent" => {
                let ty = ev.msg.get("params").and_then(|p| p.get("type")).and_then(Value::as_str);
                if req.is_none() && (ty == Some("Document") || ty.is_none()) {
                    req = Some(ev.arrived_after_ms);
                }
            }
            "Network.responseReceived" => {
                let ty = ev.msg.get("params").and_then(|p| p.get("type")).and_then(Value::as_str);
                if resp.is_none() && (ty == Some("Document") || ty.is_none()) {
                    resp = Some(ev.arrived_after_ms);
                }
            }
            "Page.domContentEventFired" => {
                if dcl.is_none() {
                    dcl = Some(ev.arrived_after_ms);
                }
            }
            "Page.loadEventFired" => {
                if load.is_none() {
                    load = Some(ev.arrived_after_ms);
                }
            }
            _ => {}
        }
    }
    let doc_fetch = match (req, resp) {
        (Some(a), Some(b)) => (b - a).max(0.0),
        _ => 0.0,
    };
    let end = load.or(dcl);
    let parse_load = match (resp, end) {
        (Some(a), Some(b)) => (b - a).max(0.0),
        _ => 0.0,
    };
    let dcl_ms = match (resp, dcl) {
        (Some(a), Some(b)) => (b - a).max(0.0),
        _ => 0.0,
    };
    (doc_fetch, parse_load, dcl_ms)
}

struct JobCtx<'a> {
    target: TargetKind,
    fixture: &'a str,
    url: &'a str,
    marker: &'a str,
    contract: &'a ReadinessContract,
    cfg: &'a Config,
    pid: u32,
    engine: Option<&'a EngineProcess>,
    perf_lines_seen: &'a mut usize,
}

async fn run_job(
    cdp: &mut CdpClient,
    session: &str,
    job: usize,
    round: usize,
    ctx: &mut JobCtx<'_>,
) -> JobRec {
    let mut rec = JobRec {
        target: ctx.target.key().to_string(),
        fixture: ctx.fixture.to_string(),
        job,
        round,
        ..Default::default()
    };
    cdp.reset_json_stats();
    let t_job = Instant::now();
    let cpu_job0 = read_tree_cpu_ms(ctx.pid);
    let nav_send = Instant::now();
    let cpu_nav0 = read_tree_cpu_ms(ctx.pid);
    let nav_res = if ctx.target == TargetKind::Chrome {
        let r = cdp
            .call_collecting_events_split(
                "Page.navigate",
                json!({ "url": ctx.url }),
                Some(session),
                ctx.cfg.timeout,
                Duration::from_millis(20),
                &["Page.loadEventFired"],
            )
            .await;
        match r {
            Ok(outcome) => {
                rec.nav_resp_ms = outcome.response_after_ms;
                let (df, pl, dcl) = chrome_event_breakdown(&outcome.events);
                rec.doc_fetch_ms = df;
                rec.parse_ms = pl;
                rec.dcl_pump_ms = dcl;
                Ok(outcome.response)
            }
            Err(e) => Err(e),
        }
    } else {
        // KYVELIX-W469A: wait for the load event so both the legacy blocking
        // navigate and the W468A non-blocking (Chrome-semantics) navigate
        // complete before readiness/extraction.
        match tokio::time::timeout(
            ctx.cfg.timeout,
            navigate_wait_load(cdp, session, ctx.url, ctx.cfg.timeout),
        )
        .await
        {
            Err(_) => Err(anyhow::anyhow!("Page.navigate timeout")),
            Ok(Ok(outcome)) => {
                rec.nav_resp_ms = outcome.response_after_ms;
                Ok(outcome.response)
            }
            Ok(Err(e)) => Err(e),
        }
    };
    rec.nav_ms = nav_send.elapsed().as_secs_f64() * 1000.0;
    rec.nav_cpu_ms = (read_tree_cpu_ms(ctx.pid) - cpu_nav0).max(0.0);
    match nav_res {
        Err(e) => {
            rec.error = Some(format!("Page.navigate: {e:#}"));
            rec.job_ms = t_job.elapsed().as_secs_f64() * 1000.0;
            rec.job_cpu_ms = (read_tree_cpu_ms(ctx.pid) - cpu_job0).max(0.0);
            return rec;
        }
        Ok(resp) => {
            if let Some(err) = resp.get("errorText").and_then(Value::as_str) {
                rec.error = Some(format!("Page.navigate errorText: {err}"));
                rec.job_ms = t_job.elapsed().as_secs_f64() * 1000.0;
                rec.job_cpu_ms = (read_tree_cpu_ms(ctx.pid) - cpu_job0).max(0.0);
                return rec;
            }
        }
    }
    if ctx.target != TargetKind::Chrome {
        if let Some(engine) = ctx.engine {
            let lines = engine.perf_lines();
            if lines.len() > *ctx.perf_lines_seen {
                let new_lines = &lines[*ctx.perf_lines_seen..];
                if let Some(commit) = new_lines.iter().rev().find_map(|l| parse_perf_commit(l)) {
                    let m = |name: &str| commit.mark_ms(name);
                    rec.perf_total_ms = commit.total_ms;
                    rec.perf_net_ms = commit.net_ms as f64;
                    rec.doc_fetch_ms = commit.net_ms as f64;
                    rec.parse_ms = m("parse");
                    rec.js_load_ms = (m("js_load") - m("prejs")).max(0.0);
                    rec.dcl_pump_ms = (m("dcl") - m("scripts")).max(0.0);
                    rec.post_parse_ms = if m("dcl") > 0.0 { (commit.total_ms - m("dcl")).max(0.0) } else { 0.0 };
                }
                *ctx.perf_lines_seen = lines.len();
            }
        }
    }
    if ctx.cfg.probe_deferred {
        if let Ok(resp) = cdp.call("Kyvelix.extract", json!({}), Some(session)).await {
            rec.deferred_before = parse_deferred(&resp);
        }
    }
    let mut native_cached: Option<NativeExtract> = None;
    if ctx.cfg.skip_ready {
        rec.found = true;
        rec.quiescent = true;
    } else {
        let mut native_done = false;
        if ctx.cfg.native_ready {
            let t_nr = Instant::now();
            let cpu_nr0 = read_tree_cpu_ms(ctx.pid);
            if let Some(nr) = try_native_ready_extract(cdp, session, ctx.marker, nav_send).await {
                let out = nr.outcome;
                rec.ready_ms = out.ready_ms;
                rec.ready_cpu_ms = (read_tree_cpu_ms(ctx.pid) - cpu_nr0).max(0.0);
                rec.checks = out.checks;
                rec.checks_eval_ms = t_nr.elapsed().as_secs_f64() * 1000.0;
                rec.checks_eval_cpu_ms = rec.ready_cpu_ms;
                rec.first_check_ms = out.ready_ms;
                rec.predicate_ms = out.predicate_ms;
                rec.found = out.found;
                rec.quiescent = out.quiescent;
                rec.native_path = true;
                native_cached = Some(nr.extract);
                native_done = true;
            }
        }
        if !native_done {
            let tr = wait_for_ready_timed(
                cdp,
                session,
                ctx.marker,
                nav_send,
                ctx.contract,
                ctx.pid,
                ctx.cfg.merge_probe,
            )
            .await;
            rec.ready_ms = tr.ready_ms;
            rec.ready_cpu_ms = tr.ready_cpu_ms;
            rec.probe_ms = tr.probe_ms;
            rec.probe_cpu_ms = tr.probe_cpu_ms;
            rec.checks = tr.checks;
            rec.checks_eval_ms = tr.checks_eval_ms;
            rec.checks_eval_cpu_ms = tr.checks_eval_cpu_ms;
            rec.checks_sleep_ms = tr.checks_sleep_ms;
            rec.first_check_ms = tr.first_check_ms;
            rec.predicate_ms = tr.predicate_ms;
            rec.found = tr.found;
            rec.quiescent = tr.quiescent;
        }
    }
    let t_ext = Instant::now();
    let cpu_ext0 = read_tree_cpu_ms(ctx.pid);
    // KYVELIX-W469A: native extraction is used for native-fastpath pages
    // (script-free; the cached readiness payload is reused, no second CDP
    // call). Script pages fall back to the JS-shim STRUCTURED_EXPR — native
    // extraction there would pay a full mirror sync (outerHTML serialize +
    // reparse) per job, which is slower under pool concurrency.
    let native_cached = if ctx.cfg.extract_mode == "native" {
        native_cached.take()
    } else {
        None
    };
    if let Some(ext) = native_cached {
        rec.extract_ms = t_ext.elapsed().as_secs_f64() * 1000.0;
        rec.extract_cpu_ms = (read_tree_cpu_ms(ctx.pid) - cpu_ext0).max(0.0);
        rec.structured_ok = native_extract_structured_ok(&ext);
        if ctx.cfg.skip_ready {
            rec.found = ext.title.contains(ctx.marker) || ext.text.contains(ctx.marker);
        }
    } else {
        let res = tokio::time::timeout(
            ctx.cfg.timeout,
            cdp.call(
                "Runtime.evaluate",
                json!({ "expression": STRUCTURED_EXPR, "returnByValue": true }),
                Some(session),
            ),
        )
        .await;
        rec.extract_ms = t_ext.elapsed().as_secs_f64() * 1000.0;
        rec.extract_cpu_ms = (read_tree_cpu_ms(ctx.pid) - cpu_ext0).max(0.0);
        match res {
            Err(_) => rec.error = Some("extract timeout".to_string()),
            Ok(Err(e)) => rec.error = Some(format!("extract: {e:#}")),
            Ok(Ok(resp)) => {
                rec.structured_ok = parse_structured_response(&resp)
                    .map(|s| s.ready())
                    .unwrap_or(false);
            }
        }
    }
    if ctx.cfg.probe_deferred {
        if let Ok(resp) = cdp.call("Kyvelix.extract", json!({}), Some(session)).await {
            rec.deferred_after = parse_deferred(&resp);
        }
    }
    let js: CdpJsonStats = cdp.json_stats();
    rec.cdp_json_ms = js.total_ms();
    rec.cdp_json_ser_ms = js.serialize_ms();
    rec.cdp_json_parse_ms = js.parse_ms();
    rec.cdp_tx_bytes = js.tx_bytes;
    rec.cdp_rx_bytes = js.rx_bytes;
    rec.cdp_messages = js.messages;
    rec.job_ms = t_job.elapsed().as_secs_f64() * 1000.0;
    rec.job_cpu_ms = (read_tree_cpu_ms(ctx.pid) - cpu_job0).max(0.0);
    rec
}

pub fn stderr_prefix_counts(text: &str) -> Vec<(String, u64)> {
    let prefixes = [
        "[W330A-DEBUG]",
        "[W333A-DEBUG]",
        "[NETREPORT-DBG]",
        "[PERF-DBG]",
        "[FRAME-WAIT]",
        "[KYVELIX-DEBUG]",
        "[W431A]",
        "[perf]",
        "[net]",
        "[boot]",
    ];
    let mut counts: Vec<(String, u64)> = prefixes.iter().map(|p| (p.to_string(), 0)).collect();
    let mut other = 0u64;
    for line in text.lines() {
        let mut hit = false;
        for (p, c) in counts.iter_mut() {
            if line.starts_with(p.as_str()) {
                *c += 1;
                hit = true;
                break;
            }
        }
        if !hit {
            other += 1;
        }
    }
    counts.push(("[other]".to_string(), other));
    counts
}

pub async fn run_one(
    cfg: &Config,
    target: TargetKind,
    fixture: &str,
    engine_bin: &str,
    server: &SweepServer,
) -> Result<RunResult> {
    let port = free_port()?;
    let t_spawn = Instant::now();
    let mut proc = spawn_target(cfg, target, engine_bin, port)?;
    let boot_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;
    let pid = proc.pid();
    let ws_url = proc.ws_url().to_string();
    let stderr_file = match &proc {
        Spawned::Engine(p) => p.stderr_file_path().map(|p| p.to_path_buf()),
        _ => None,
    };
    let contract = ReadinessContract {
        timeout: cfg.timeout,
        poll: cfg.poll,
        quiet_ms: cfg.quiet_ms,
        quiesce_grace_ms: cfg.grace_ms,
        include_title: true,
        include_shadow: true,
        include_iframes: true,
    };
    let url = fixture_url(server.port, fixture);
    let marker = marker_for(fixture);

    let result = async {
        let mut cdp = CdpClient::connect(&ws_url).await?;
        cdp.set_timeouts(cfg.timeout, cfg.timeout + Duration::from_secs(5));
        cdp.enable_json_stats();
        for m in ["Runtime.enable", "Page.enable", "Log.enable"] {
            let _ = cdp.call(m, json!({}), None).await;
        }
        let t_setup = Instant::now();
        let cpu_setup0 = read_tree_cpu_ms(pid);
        let (mut tid, mut sid) = open_tab(&mut cdp, target).await?;
        let setup_ms = t_setup.elapsed().as_secs_f64() * 1000.0;
        let setup_cpu_ms = (read_tree_cpu_ms(pid) - cpu_setup0).max(0.0);
        let mem_before = crate::acceptance::read_tree_mem(pid);
        let cpu_start = read_tree_cpu_ms(pid);
        let run_start = Instant::now();
        let mut jobs: Vec<JobRec> = Vec::new();
        let mut perf_lines_seen = 0usize;
        let total = cfg.warmup + cfg.jobs;
        let mut close_sum_ms = 0.0;
        let mut close_sum_cpu = 0.0;
        for idx in 0..total {
            let mut attach_ms = 0.0;
            let mut attach_cpu = 0.0;
            if cfg.newtab {
                let t0 = Instant::now();
                let c0 = read_tree_cpu_ms(pid);
                let (ntid, nsid) = open_tab(&mut cdp, target).await?;
                attach_ms = t0.elapsed().as_secs_f64() * 1000.0;
                attach_cpu = (read_tree_cpu_ms(pid) - c0).max(0.0);
                tid = ntid;
                sid = nsid;
            }
            let engine_ref = match &proc {
                Spawned::Engine(p) => Some(p),
                _ => None,
            };
            let mut ctx = JobCtx {
                target,
                fixture,
                url: &url,
                marker,
                contract: &contract,
                cfg,
                pid,
                engine: engine_ref,
                perf_lines_seen: &mut perf_lines_seen,
            };
            let mut rec = run_job(&mut cdp, &sid, idx, idx, &mut ctx).await;
            rec.attach_ms = attach_ms;
            rec.attach_cpu_ms = attach_cpu;
            if cfg.newtab {
                let t0 = Instant::now();
                let c0 = read_tree_cpu_ms(pid);
                let _ = cdp
                    .call("Target.closeTarget", json!({ "targetId": tid }), None)
                    .await;
                rec.close_ms = t0.elapsed().as_secs_f64() * 1000.0;
                rec.close_cpu_ms = (read_tree_cpu_ms(pid) - c0).max(0.0);
                close_sum_ms += rec.close_ms;
                close_sum_cpu += rec.close_cpu_ms;
            }
            if idx >= cfg.warmup {
                jobs.push(rec);
            }
        }
        let run_wall_ms = run_start.elapsed().as_secs_f64() * 1000.0;
        let cpu_end = read_tree_cpu_ms(pid);
        let mem_end = crate::acceptance::read_tree_mem(pid);
        let mut teardown_ms = 0.0;
        let mut teardown_cpu = 0.0;
        if !cfg.newtab {
            let t0 = Instant::now();
            let c0 = read_tree_cpu_ms(pid);
            let _ = cdp
                .call("Target.closeTarget", json!({ "targetId": tid }), None)
                .await;
            teardown_ms = t0.elapsed().as_secs_f64() * 1000.0;
            teardown_cpu = (read_tree_cpu_ms(pid) - c0).max(0.0);
        } else {
            teardown_ms = close_sum_ms;
            teardown_cpu = close_sum_cpu;
        }
        let cpu_ms = (cpu_end - cpu_start).max(0.0);
        let pss_end = mem_end.pss_kb as f64 / 1024.0;
        let pss_peak = pss_end.max(mem_before.pss_kb as f64 / 1024.0);
        Ok::<(Vec<JobRec>, f64, f64, f64, f64, f64, f64, f64, f64, f64), anyhow::Error>((
            jobs, setup_ms, setup_cpu_ms, teardown_ms, teardown_cpu, run_wall_ms, cpu_ms,
            pss_end, pss_peak, boot_ms,
        ))
    }
    .await;

    let (stderr_lines, stderr_bytes, stderr_prefixes) = match &proc {
        Spawned::Engine(p) => {
            if let Some(path) = &stderr_file {
                let _ = p;
                let text = fs::read_to_string(path).unwrap_or_default();
                let lines = text.lines().count() as u64;
                let bytes = text.len() as u64;
                (lines, bytes, stderr_prefix_counts(&text))
            } else {
                (p.stderr_line_count(), p.stderr_byte_count(), Vec::new())
            }
        }
        _ => (0, 0, Vec::new()),
    };
    proc.kill();
    if let Some(path) = &stderr_file {
        let _ = fs::remove_file(path);
    }
    let (jobs, setup_ms, setup_cpu_ms, teardown_ms, teardown_cpu, run_wall_ms, cpu_ms, pss_end, pss_peak, boot_ms) = result?;
    let stats = summarize(
        &jobs, setup_ms, setup_cpu_ms, teardown_ms, teardown_cpu, stderr_lines, stderr_bytes,
        run_wall_ms, cpu_ms, pss_end, pss_peak,
    );
    let completed = jobs.iter().filter(|j| j.ok()).count();
    let failed = jobs.len().saturating_sub(completed);
    Ok(RunResult {
        label: cfg.label.clone(),
        target: target.key().to_string(),
        fixture: fixture.to_string(),
        jobs_requested: cfg.jobs,
        jobs_completed: completed,
        jobs_failed: failed,
        stderr_mode: cfg.stderr_mode.clone(),
        native_fastpath: cfg.native_fastpath.clone(),
        newtab: cfg.newtab,
        skip_ready: cfg.skip_ready,
        extract_mode: cfg.extract_mode.clone(),
        probe_deferred: cfg.probe_deferred,
        boot_ms,
        stats,
        stderr_prefix_counts: stderr_prefixes,
        jobs,
    })
}

// ===========================================================================
// Rendering
// ===========================================================================

pub fn render_phase_table(results: &[RunResult]) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "{:<7} {:<8} {:<5} {:>4} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7}\n",
        "target", "fixture", "mode", "n", "job_ms", "jobCPU", "nav_ms", "navCPU", "fetch", "parse", "jsload", "dclpmp", "rdy_ms", "rdyCPU", "probe", "chk_ms", "chkCPU", "sleep", "ext_ms", "extCPU", "json_ms"
    ));
    for r in results {
        let st = &r.stats;
        let mode = format!("{}{}{}", r.stderr_mode, if r.skip_ready { "-nr" } else { "" }, if r.newtab { "-nt" } else { "" });
        s.push_str(&format!(
            "{:<7} {:<8} {:<5} {:>4} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.2}\n",
            r.target, r.fixture, mode, st.n, st.job_med, st.job_cpu_avg, st.nav_med, st.nav_cpu_avg,
            st.doc_fetch_med, st.parse_med, st.js_load_med, st.dcl_pump_med, st.ready_med, st.ready_cpu_avg,
            st.probe_med, st.checks_eval_med, st.checks_eval_cpu_avg, st.checks_sleep_med, st.extract_med,
            st.extract_cpu_avg, st.cdp_json_avg
        ));
    }
    s
}

pub fn render_aux_table(results: &[RunResult]) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "{:<7} {:<8} {:<5} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7}\n",
        "target", "fixture", "mode", "setup", "setupC", "teardn", "tdCPU", "attach", "close", "chk#", "firstC", "pred", "jsonSer", "jsonPar", "txB", "rxB", "lines/j", "B/j"
    ));
    for r in results {
        let st = &r.stats;
        let mode = format!("{}{}{}", r.stderr_mode, if r.skip_ready { "-nr" } else { "" }, if r.newtab { "-nt" } else { "" });
        s.push_str(&format!(
            "{:<7} {:<8} {:<5} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.2} {:>7.2} {:>7.0} {:>7.0} {:>7.1} {:>7.0}\n",
            r.target, r.fixture, mode, st.setup_ms, st.setup_cpu_ms, st.teardown_ms, st.teardown_cpu_ms,
            st.attach_med, st.close_med, st.checks_med, st.first_check_med, st.predicate_med,
            st.cdp_json_ser_avg, st.cdp_json_parse_avg, st.cdp_tx_avg, st.cdp_rx_avg,
            st.stderr_lines_per_job, st.stderr_bytes_per_job
        ));
    }
    s
}

pub fn render_run_line(r: &RunResult) -> String {
    let st = &r.stats;
    format!(
        "[w464] {:<7} {:<8} mode={} n={} ok={} | job {:.1}ms cpu {:.1}ms | nav {:.1}/{:.1} rdy {:.1}/{:.1} ext {:.1}/{:.1} json {:.2} | setup {:.1}/{:.1} teardown {:.1}/{:.1} | {:.2} jobs/s {:.2} cores | PSS {:.1}/{:.1}MB | stderr {:.1} lines/j {:.0} B/j | deferred {}/{} native {}/{}",
        r.target, r.fixture, r.stderr_mode, st.n, st.ok, st.job_med, st.job_cpu_avg,
        st.nav_med, st.nav_cpu_avg, st.ready_med, st.ready_cpu_avg, st.extract_med, st.extract_cpu_avg,
        st.cdp_json_avg, st.setup_ms, st.setup_cpu_ms, st.teardown_ms, st.teardown_cpu_ms,
        st.jobs_per_sec, st.cores_used, st.pss_mb_end, st.pss_mb_peak,
        st.stderr_lines_per_job, st.stderr_bytes_per_job, st.deferred_before_true, st.deferred_after_true,
        st.native_path, st.n
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(job_ms: f64, nav: f64, ready: f64, ext: f64) -> JobRec {
        JobRec {
            target: "quickjs".to_string(),
            fixture: "static".to_string(),
            job: 0,
            round: 0,
            nav_ms: nav,
            nav_cpu_ms: nav * 0.5,
            ready_ms: ready,
            ready_cpu_ms: ready * 0.5,
            extract_ms: ext,
            extract_cpu_ms: ext * 0.5,
            job_ms,
            job_cpu_ms: job_ms * 0.5,
            structured_ok: true,
            found: true,
            quiescent: true,
            ..Default::default()
        }
    }

    #[test]
    fn summarize_phase_averages_and_medians() {
        let jobs = vec![rec(100.0, 50.0, 20.0, 10.0), rec(200.0, 100.0, 40.0, 20.0)];
        let st = summarize(&jobs, 5.0, 2.0, 3.0, 1.0, 100, 4000, 1000.0, 500.0, 10.0, 12.0);
        assert_eq!(st.n, 2);
        assert_eq!(st.ok, 2);
        assert!((st.job_med - 150.0).abs() < 1e-9);
        assert!((st.job_cpu_avg - 75.0).abs() < 1e-9);
        assert!((st.nav_med - 75.0).abs() < 1e-9);
        assert!((st.ready_med - 30.0).abs() < 1e-9);
        assert!((st.extract_med - 15.0).abs() < 1e-9);
        assert!((st.stderr_lines_per_job - 50.0).abs() < 1e-9);
        assert!((st.jobs_per_sec - 2.0).abs() < 1e-9);
        assert!((st.cores_used - 0.5).abs() < 1e-9);
    }

    #[test]
    fn stderr_prefix_counts_classifies_lines() {
        let text = "[W330A-DEBUG] a\n[W330A-DEBUG] b\n[perf] commit x\nrandom\n[net] y\n";
        let c = stderr_prefix_counts(text);
        let get = |p: &str| c.iter().find(|(k, _)| k == p).map(|(_, v)| *v).unwrap_or(0);
        assert_eq!(get("[W330A-DEBUG]"), 2);
        assert_eq!(get("[perf]"), 1);
        assert_eq!(get("[net]"), 1);
        assert_eq!(get("[other]"), 1);
    }

    #[test]
    fn native_extract_parse_checks_marker() {
        let resp = json!({"ok": true, "title": "T", "text": "hello W464-MARKER world"});
        let (ok, found) = parse_native_extract(&resp, "W464-MARKER");
        assert!(ok);
        assert!(found);
        let resp2 = json!({"ok": true, "title": "", "text": "x"});
        let (ok2, found2) = parse_native_extract(&resp2, "W464-MARKER");
        assert!(!ok2);
        assert!(!found2);
    }

    #[test]
    fn deferred_flag_parse() {
        assert_eq!(parse_deferred(&json!({"deferred_js_dom": true})), Some(true));
        assert_eq!(parse_deferred(&json!({"deferred_js_dom": false})), Some(false));
        assert_eq!(parse_deferred(&json!({})), None);
    }

    #[test]
    fn render_tables_have_headers_and_rows() {
        let jobs = vec![rec(100.0, 50.0, 20.0, 10.0)];
        let st = summarize(&jobs, 5.0, 2.0, 3.0, 1.0, 10, 100, 1000.0, 500.0, 10.0, 12.0);
        let r = RunResult {
            label: "t".to_string(),
            target: "quickjs".to_string(),
            fixture: "static".to_string(),
            jobs_requested: 1,
            jobs_completed: 1,
            jobs_failed: 0,
            stderr_mode: "pipe".to_string(),
            native_fastpath: None,
            newtab: false,
            skip_ready: false,
            extract_mode: "js".to_string(),
            probe_deferred: false,
            boot_ms: 1.0,
            stats: st,
            stderr_prefix_counts: Vec::new(),
            jobs,
        };
        let t = render_phase_table(&[r.clone()]);
        assert!(t.contains("jobCPU"));
        assert!(t.contains("quickjs"));
        let a = render_aux_table(&[r.clone()]);
        assert!(a.contains("lines/j"));
        let l = render_run_line(&r);
        assert!(l.contains("[w464]"));
    }
}
