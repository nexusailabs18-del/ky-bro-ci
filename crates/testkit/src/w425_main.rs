//! kyvelix-w425 — Wave 425 global bottleneck sweep A–Z (testkit only).
//!
//! Fresh-engine (QuickJS default + JSC opt-in) and native Chrome-for-Testing
//! 131 measurement over 10 deterministic saved-fixture site classes (a–j)
//! plus live sites where reachable. Per run: nav, doc fetch, parse,
//! parseFragment, JS load, DCL pump, post-parse, TTE, requests/bytes, RSS/PSS,
//! CPU ms, and engine `[perf]` phase marks. Tables + JSON written outside the
//! repo (`/tmp/opencode`).

use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use testkit::acceptance::{read_tree_cpu_ms, read_tree_mem};
use testkit::harness::{
    classify_engine_stack, find_burst_event, parse_net_fetch, parse_perf_commit, parse_perf_eval,
    summarize_net_requests, CdpClient, EngineProcess, ENGINE_PROBE_EXPR,
};
use testkit::readiness::ChromeProcess;
use testkit::replay::ReqRec;
use testkit::scrape::{extraction_expr_for, wait_for_extraction};
use testkit::w425::{
    aggregate, parse_nav_timing, render_resource_table, render_timing_table, site_fixture_dir,
    summarize_requests, RunRec, SweepServer, SweepSite, LIVE_SITES, LOCAL_SITES,
};

const DEFAULT_CHROME: &str = "/mnt/temp/chrome-for-testing/chrome-linux64/chrome";
const NAV_TIMING_EXPR: &str = "(() => { try { const e=performance.getEntriesByType('navigation')[0]; if(!e) return null; return JSON.stringify({rs:e.responseStart, re:e.responseEnd, dcls:e.domContentLoadedEventStart, dcle:e.domContentLoadedEventEnd, le:e.loadEventEnd, dur:e.duration, ts:e.transferSize, ebs:e.encodedBodySize, dbs:e.decodedBodySize}); } catch(e){ return null; } })()";
const LOAD_TIMES_EXPR: &str =
    "JSON.stringify((globalThis[Symbol.for('kyvelix.internal')]||{}).__kyLoadTimes||null)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetKind {
    QuickJs,
    Jsc,
    Chrome,
}

impl TargetKind {
    fn key(self) -> &'static str {
        match self {
            Self::QuickJs => "quickjs",
            Self::Jsc => "jsc",
            Self::Chrome => "chrome",
        }
    }
    fn extra_args(self) -> Vec<&'static str> {
        match self {
            // Extraction default selects QuickJS without an explicit flag;
            // passing no --js-backend also verifies the W408A default selector.
            Self::QuickJs => Vec::new(),
            Self::Jsc => vec!["--js-backend", "jsc"],
            Self::Chrome => Vec::new(),
        }
    }
}

struct Config {
    runs: usize,
    chrome_runs: usize,
    engine: String,
    chrome: String,
    only: String,
    class_filter: Option<String>,
    json_out: String,
    timeout: Duration,
    settle: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            runs: 5,
            chrome_runs: 5,
            engine: String::new(),
            chrome: DEFAULT_CHROME.to_string(),
            only: "all".to_string(),
            class_filter: None,
            json_out: "/tmp/opencode/w425a-sweep.json".to_string(),
            timeout: Duration::from_secs(30),
            settle: Duration::from_millis(60),
        }
    }
}

fn free_port() -> Result<u16> {
    let l = TcpListener::bind(("127.0.0.1", 0))?;
    let port = l.local_addr()?.port();
    drop(l);
    Ok(port)
}

fn parse_args() -> Result<Config> {
    let mut cfg = Config::default();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--runs" => cfg.runs = args.next().context("--runs N")?.parse()?,
            "--chrome-runs" => cfg.chrome_runs = args.next().context("--chrome-runs N")?.parse()?,
            "--engine" => cfg.engine = args.next().context("--engine PATH")?,
            "--chrome" => cfg.chrome = args.next().context("--chrome PATH")?,
            "--only" => cfg.only = args.next().context("--only local|live|all")?,
            "--class" => cfg.class_filter = Some(args.next().context("--class KEY")?),
            "--json" => cfg.json_out = args.next().context("--json PATH")?,
            "--timeout-ms" => {
                cfg.timeout = Duration::from_millis(args.next().context("--timeout-ms N")?.parse()?)
            }
            "--settle-ms" => {
                cfg.settle = Duration::from_millis(args.next().context("--settle-ms N")?.parse()?)
            }
            "--help" | "-h" => {
                println!("kyvelix-w425 --engine PATH [--chrome PATH] [--runs 5] [--chrome-runs 5] [--only local|live|all] [--class KEY] [--json PATH] [--timeout-ms N] [--settle-ms N]");
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument {other}"),
        }
    }
    if cfg.engine.is_empty() {
        anyhow::bail!("--engine PATH is required");
    }
    Ok(cfg)
}

fn summarize_net(summary: &testkit::harness::NetRequestSummary) -> String {
    summary
        .by_type
        .iter()
        .map(|(t, n)| format!("{}={}", t, n))
        .collect::<Vec<_>>()
        .join(";")
}

fn nav_timing_from_resp(resp: &Value) -> (f64, f64, f64, f64) {
    let raw = resp
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if raw.is_empty() {
        return (0.0, 0.0, 0.0, 0.0);
    }
    parse_nav_timing(raw).unwrap_or((0.0, 0.0, 0.0, 0.0))
}

fn local_req_fields(reqs: &[ReqRec]) -> (u64, u64, String) {
    let count = reqs.len() as u64;
    let bytes: u64 = reqs.iter().map(|r| r.bytes).sum();
    (count, bytes, summarize_requests(reqs))
}

fn live_req_fields(events: &[testkit::harness::BurstEvent], commit: Option<&testkit::harness::PerfCommit>, net_lines: &[testkit::harness::NetFetch], html_bytes: u64) -> (u64, u64, u64, f64, String) {
    let summary = summarize_net_requests(events);
    let net_ms: f64 = net_lines.iter().map(|n| n.ms).sum();
    let net_n = net_lines.len() as u64;
    let (mut count, mut bytes, mut rs) = (
        summary.requests as u64,
        summary.encoded_bytes.max(0) as u64,
        summarize_net(&summary),
    );
    if count == 0 {
        count = commit.map(|c| c.net_fetches).unwrap_or(0).max(net_n);
        bytes = html_bytes;
        rs = if net_n > 0 { format!("net_lines={}", net_n) } else { String::new() };
    }
    let nf = commit.map(|c| c.net_fetches).unwrap_or(0).max(net_n);
    (count, bytes, nf, net_ms, rs)
}

#[allow(clippy::too_many_arguments)]
async fn drive_engine(
    cfg: &Config,
    site: &SweepSite,
    kind: &str,
    target: TargetKind,
    run_idx: usize,
    detect: bool,
) -> Result<RunRec> {
    let fixture_dir = site_fixture_dir(site);
    let server = match (&fixture_dir, site.fixture) {
        (Some(dir), Some(_)) => Some(SweepServer::start(dir)?),
        _ => None,
    };
    let url = if let Some(s) = &server {
        s.url()
    } else {
        site.live_url.context("no live url")?.to_string()
    };
    let port = free_port()?;
    let envs = [
        ("KYVELIX_EXTRACTION_MODE", "1"),
        ("KYVELIX_PERF_TIMING", "1"),
        ("KYVELIX_BOOT_PROFILE", "1"),
        ("KYVELIX_NET_TIMING", "1"),
    ];
    let unset = ["KYVELIX_BLOCK_VISUAL_RESOURCES"];
    let extra = target.extra_args();
    let t_spawn = Instant::now();
    let mut proc = EngineProcess::spawn_with_env(&cfg.engine, port, &extra, &envs, &unset)?;
    let pid = proc.pid;
    let boot_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;
    let ws_url = proc.ws_url.clone();

    let result = async {
        let mut cdp = CdpClient::connect(&ws_url).await?;
        for m in ["Runtime.enable", "Page.enable", "Log.enable"] {
            cdp.call(m, json!({}), None).await?;
        }
        let target_id: String = cdp
            .call("Target.createTarget", json!({ "url": "about:blank" }), None)
            .await?
            .get("targetId")
            .and_then(|v| v.as_str())
            .context("no targetId")?
            .to_string();
        let session: String = cdp
            .call("Target.attachToTarget", json!({ "targetId": target_id, "flatten": true }), None)
            .await?
            .get("sessionId")
            .and_then(|v| v.as_str())
            .context("no sessionId")?
            .to_string();
        for m in ["Runtime.enable", "Page.enable", "Network.enable"] {
            cdp.call(m, json!({}), Some(&session)).await?;
        }
        if let Some(s) = &server {
            s.reset();
        }
        let setup_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;
        let cpu_before = read_tree_cpu_ms(pid);
        let nav_send = Instant::now();
        let nav = cdp
            .call_collecting_events_split(
                "Page.navigate",
                json!({ "url": url }),
                Some(&session),
                cfg.timeout,
                Duration::from_millis(2000),
                &["Page.loadEventFired"],
            )
            .await?;
        if let Some(err) = nav.response.get("errorText") {
            anyhow::bail!("Page.navigate error: {err}");
        }
        let nav_ms = nav.response_after_ms;
        let dcl_ms = find_burst_event(&nav.events, "Page.domContentEventFired", Some(&session))
            .map(|e| e.arrived_after_ms)
            .unwrap_or(0.0);
        let load_ms = find_burst_event(&nav.events, "Page.loadEventFired", Some(&session))
            .map(|e| e.arrived_after_ms)
            .unwrap_or(0.0);

        let expr = extraction_expr_for(site.marker);
        let outcome = wait_for_extraction(
            &mut cdp,
            &session,
            &expr,
            nav_send,
            cfg.timeout,
            Duration::from_millis(2),
        )
        .await;
        let tte_ms = outcome.ready_ms;
        let e2e_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;
        let cpu_after = read_tree_cpu_ms(pid);
        let mem = read_tree_mem(pid);

        // After-TTE probes (never inflate TTE).
        let lt_resp = cdp
            .call(
                "Runtime.evaluate",
                json!({ "expression": LOAD_TIMES_EXPR, "returnByValue": true }),
                Some(&session),
            )
            .await
            .ok();
        let parse_fragment_ms = lt_resp
            .as_ref()
            .and_then(|r| r.get("result"))
            .and_then(|r| r.get("value"))
            .and_then(|v| v.as_str())
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.as_array().cloned())
            .and_then(|a| a.first().and_then(|x| x.as_f64()))
            .unwrap_or(0.0);
        let navt_resp = cdp
            .call(
                "Runtime.evaluate",
                json!({ "expression": NAV_TIMING_EXPR, "returnByValue": true }),
                Some(&session),
            )
            .await
            .unwrap_or(json!({}));
        let (nav_resp_end_ms, nav_dcl_end_ms, nav_load_end_ms, nav_transfer_bytes) =
            nav_timing_from_resp(&navt_resp);
        let mut detected = String::new();
        if detect {
            if let Ok(probe) = cdp
                .call(
                    "Runtime.evaluate",
                    json!({ "expression": ENGINE_PROBE_EXPR, "returnByValue": true }),
                    Some(&session),
                )
                .await
            {
                let stack = probe
                    .get("result")
                    .and_then(|r| r.get("value"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                detected = classify_engine_stack(stack).to_string();
            }
        }
        if !cfg.settle.is_zero() {
            tokio::time::sleep(cfg.settle).await;
        }
        let lines = proc.perf_lines();
        let commit = lines.iter().rev().find_map(|l| parse_perf_commit(l));
        let eval = lines.iter().rev().find_map(|l| parse_perf_eval(l));
        let net_lines: Vec<_> = lines.iter().filter_map(|l| parse_net_fetch(l)).collect();
        let mut marks = BTreeMap::new();
        if let Some(c) = &commit {
            for (n, ms, _rss) in &c.marks {
                marks.insert(n.clone(), *ms);
            }
        }
        let m = |name: &str| commit.as_ref().map(|c| c.mark_ms(name)).unwrap_or(0.0);
        let commit_total = commit.as_ref().map(|c| c.total_ms).unwrap_or(0.0);
        let html_bytes = commit.as_ref().map(|c| c.html_bytes as u64).unwrap_or(0);
        let parse_ms = m("parse");
        let js_load_ms = (m("js_load") - m("prejs")).max(0.0);
        let dcl_mark = m("dcl");
        let scripts_mark = m("scripts");
        let dcl_pump_ms = (dcl_mark - scripts_mark).max(0.0);
        let post_parse_ms = if dcl_mark > 0.0 {
            (commit_total - dcl_mark).max(0.0)
        } else {
            0.0
        };
        let doc_fetch_ms = if commit_total > 0.0 {
            (nav_ms - commit_total).max(0.0)
        } else {
            nav_ms
        };
        let post_dcl_ms = (tte_ms - dcl_ms).max(0.0);

        let (req_count, req_bytes, req_summary) = if let Some(s) = &server {
            let reqs = s.snapshot();
            local_req_fields(&reqs)
        } else {
            let (c, b, _nf, _ms, rs) = live_req_fields(
                &nav.events,
                commit.as_ref(),
                &net_lines,
                html_bytes,
            );
            (c, b, rs)
        };
        let (_, _, net_fetches, net_ms, _) = live_req_fields(
            &nav.events,
            commit.as_ref(),
            &net_lines,
            html_bytes,
        );

        Ok::<RunRec, anyhow::Error>(RunRec {
            site: site.key.to_string(),
            class: site.class.to_string(),
            kind: kind.to_string(),
            target: target.key().to_string(),
            run: run_idx,
            url: url.clone(),
            marker_found: outcome.found,
            checks: outcome.checks,
            boot_ms,
            setup_ms,
            e2e_ms,
            nav_ms,
            doc_fetch_ms,
            dcl_ms,
            load_ms,
            parse_ms,
            parse_fragment_ms,
            js_load_ms,
            dcl_pump_ms,
            post_parse_ms,
            tte_ms,
            post_dcl_ms,
            req_count,
            req_bytes,
            net_fetches,
            net_ms,
            html_bytes,
            script_count: eval.as_ref().map(|e| e.scripts as u64).unwrap_or(0),
            script_kb: eval.as_ref().map(|e| e.bytes_kb).unwrap_or(0),
            eval_ms: eval.as_ref().map(|e| e.total_ms).unwrap_or(0.0),
            rss_kb: mem.rss_kb,
            pss_kb: mem.pss_kb,
            cpu_nav_ms: (cpu_after - cpu_before).max(0.0),
            cpu_total_ms: cpu_after,
            req_summary,
            nav_resp_end_ms,
            nav_dcl_end_ms,
            nav_load_end_ms,
            nav_transfer_bytes,
            marks,
            detected,
        })
    }
    .await;
    proc.kill();
    result
}

#[allow(clippy::too_many_arguments)]
async fn drive_chrome(
    cfg: &Config,
    site: &SweepSite,
    kind: &str,
    run_idx: usize,
    tag: usize,
) -> Result<RunRec> {
    let fixture_dir = site_fixture_dir(site);
    let server = match (&fixture_dir, site.fixture) {
        (Some(dir), Some(_)) => Some(SweepServer::start(dir)?),
        _ => None,
    };
    let url = if let Some(s) = &server {
        s.url()
    } else {
        site.live_url.context("no live url")?.to_string()
    };
    let port = free_port()?;
    let profile: PathBuf = std::path::Path::new("/tmp/opencode")
        .join(format!("w425a-chrome-{}-{}", std::process::id(), tag));
    let _ = std::fs::remove_dir_all(&profile);
    let t_spawn = Instant::now();
    let mut proc = ChromeProcess::spawn(&cfg.chrome, port, &profile)?;
    let pid = proc.pid;
    let boot_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;
    let ws_url = proc.ws_url.clone();
    let result = async {
        let mut cdp = CdpClient::connect(&ws_url).await?;
        let target_id: String = cdp
            .call("Target.createTarget", json!({ "url": "about:blank" }), None)
            .await?
            .get("targetId")
            .and_then(|v| v.as_str())
            .context("no targetId")?
            .to_string();
        let session: String = cdp
            .call("Target.attachToTarget", json!({ "targetId": target_id, "flatten": true }), None)
            .await?
            .get("sessionId")
            .and_then(|v| v.as_str())
            .context("no sessionId")?
            .to_string();
        for m in ["Runtime.enable", "Page.enable", "Network.enable"] {
            cdp.call(m, json!({}), Some(&session)).await?;
        }
        if let Some(s) = &server {
            s.reset();
        }
        let setup_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;
        let cpu_before = read_tree_cpu_ms(pid);
        let nav_send = Instant::now();
        let nav = cdp
            .call_collecting_events_split(
                "Page.navigate",
                json!({ "url": url }),
                Some(&session),
                cfg.timeout,
                Duration::from_millis(2000),
                &["Page.loadEventFired"],
            )
            .await?;
        if let Some(err) = nav.response.get("errorText") {
            anyhow::bail!("Page.navigate error: {err}");
        }
        let nav_ms = nav.response_after_ms;
        let dcl_ms = find_burst_event(&nav.events, "Page.domContentEventFired", Some(&session))
            .map(|e| e.arrived_after_ms)
            .unwrap_or(0.0);
        let load_ms = find_burst_event(&nav.events, "Page.loadEventFired", Some(&session))
            .map(|e| e.arrived_after_ms)
            .unwrap_or(0.0);
        let expr = extraction_expr_for(site.marker);
        let outcome = wait_for_extraction(
            &mut cdp,
            &session,
            &expr,
            nav_send,
            cfg.timeout,
            Duration::from_millis(2),
        )
        .await;
        let tte_ms = outcome.ready_ms;
        let e2e_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;
        let cpu_after = read_tree_cpu_ms(pid);
        let mem = read_tree_mem(pid);
        let navt_resp = cdp
            .call(
                "Runtime.evaluate",
                json!({ "expression": NAV_TIMING_EXPR, "returnByValue": true }),
                Some(&session),
            )
            .await
            .unwrap_or(json!({}));
        let (nav_resp_end_ms, nav_dcl_end_ms, nav_load_end_ms, nav_transfer_bytes) =
            nav_timing_from_resp(&navt_resp);
        if !cfg.settle.is_zero() {
            tokio::time::sleep(cfg.settle).await;
        }
        let summary = summarize_net_requests(&nav.events);
        let html_bytes = summary.encoded_bytes.max(0) as u64;
        let (req_count, req_bytes, req_summary) = if let Some(s) = &server {
            let reqs = s.snapshot();
            local_req_fields(&reqs)
        } else {
            (
                summary.requests as u64,
                summary.encoded_bytes.max(0) as u64,
                summarize_net(&summary),
            )
        };
        let post_dcl_ms = (tte_ms - dcl_ms).max(0.0);
        Ok::<RunRec, anyhow::Error>(RunRec {
            site: site.key.to_string(),
            class: site.class.to_string(),
            kind: kind.to_string(),
            target: "chrome".to_string(),
            run: run_idx,
            url: url.clone(),
            marker_found: outcome.found,
            checks: outcome.checks,
            boot_ms,
            setup_ms,
            e2e_ms,
            nav_ms,
            doc_fetch_ms: nav_resp_end_ms,
            dcl_ms,
            load_ms,
            parse_ms: 0.0,
            parse_fragment_ms: 0.0,
            js_load_ms: 0.0,
            dcl_pump_ms: 0.0,
            post_parse_ms: 0.0,
            tte_ms,
            post_dcl_ms,
            req_count,
            req_bytes,
            net_fetches: summary.requests as u64,
            net_ms: 0.0,
            html_bytes,
            script_count: 0,
            script_kb: 0,
            eval_ms: 0.0,
            rss_kb: mem.rss_kb,
            pss_kb: mem.pss_kb,
            cpu_nav_ms: (cpu_after - cpu_before).max(0.0),
            cpu_total_ms: cpu_after,
            req_summary,
            nav_resp_end_ms,
            nav_dcl_end_ms,
            nav_load_end_ms,
            nav_transfer_bytes,
            marks: BTreeMap::new(),
            detected: "chrome".to_string(),
        })
    }
    .await;
    proc.kill();
    result
}

async fn run_suite(cfg: &Config, sites: &[SweepSite], kind: &str, runs: &mut Vec<RunRec>, fail: &mut usize) {
    for site in sites {
        if let Some(f) = &cfg.class_filter {
            if site.key != f && !site.class.contains(f) {
                continue;
            }
        }
        for target in [TargetKind::QuickJs, TargetKind::Jsc, TargetKind::Chrome] {
            let n = if target == TargetKind::Chrome {
                cfg.chrome_runs
            } else {
                cfg.runs
            };
            for i in 0..n {
                let res = match target {
                    TargetKind::Chrome => {
                        drive_chrome(cfg, site, kind, i, runs.len()).await
                    }
                    _ => drive_engine(cfg, site, kind, target, i, i == 0).await,
                };
                match res {
                    Ok(r) => {
                        println!(
                            "[w425] {:<20} {:<4} {:<7} run {}/{} | nav {:>7.1} parseF {:>6.1} js {:>6.1} dclP {:>5.1} TTE {:>7.1} (p95 later) | req {} / {}B | RSS {:.1} PSS {:.1} CPU {:.1} | found {} {}",
                            site.key, kind, target.key(), i + 1, n, r.nav_ms,
                            r.parse_fragment_ms, r.js_load_ms, r.dcl_pump_ms, r.tte_ms,
                            r.req_count, r.req_bytes, r.rss_kb as f64 / 1024.0,
                            r.pss_kb as f64 / 1024.0, r.cpu_nav_ms, r.marker_found,
                            if i == 0 { r.detected.as_str() } else { "" }
                        );
                        runs.push(r);
                    }
                    Err(e) => {
                        *fail += 1;
                        eprintln!("[w425] {} {} run {} FAILED: {:#}", site.key, target.key(), i + 1, e);
                    }
                }
            }
        }
    }
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[w425] argument error: {e:#}");
            std::process::exit(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[w425] runtime: {e}");
            std::process::exit(2);
        }
    };
    let res: Result<()> = runtime.block_on(async {
        let mut runs: Vec<RunRec> = Vec::new();
        let mut fail = 0usize;
        if cfg.only == "all" || cfg.only == "local" {
            run_suite(&cfg, LOCAL_SITES, "local", &mut runs, &mut fail).await;
        }
        if cfg.only == "all" || cfg.only == "live" {
            run_suite(&cfg, LIVE_SITES, "live", &mut runs, &mut fail).await;
        }
        let aggs = aggregate(&runs);
        println!();
        println!("===== W425A LOCAL FIXTURE SWEEP (median ms; n per site-target) =====");
        print!("{}", render_timing_table(&aggs, "local"));
        println!();
        print!("{}", render_resource_table(&aggs, "local"));
        println!();
        println!("===== W425A LIVE SWEEP (median ms) =====");
        print!("{}", render_timing_table(&aggs, "live"));
        println!();
        print!("{}", render_resource_table(&aggs, "live"));
        let doc = json!({
            "label": "w425a",
            "extraction_mode": true,
            "runs": runs,
            "aggregates": aggs,
            "failures": fail,
        });
        std::fs::write(&cfg.json_out, serde_json::to_string_pretty(&doc)?)
            .with_context(|| format!("write {}", cfg.json_out))?;
        println!();
        println!(
            "[w425] runs={} failures={} json={} | W425A_SWEEP_DONE",
            runs.len(), fail, cfg.json_out
        );
        Ok(())
    });
    if let Err(e) = res {
        eprintln!("[w425] ERROR: {e:#}");
        std::process::exit(2);
    }
}
