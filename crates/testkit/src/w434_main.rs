//! kyvelix-w434 — extraction-mode synchronous resource-loading diagnosis
//! (testkit only; read-only on every other crate).
//!
//! Reproduces the W425A parser cliff on deterministic fixtures and separates
//! network-stall from parse-CPU by (a) parsing the engine's
//! `[perf] parseFragment spans` attribution and (b) injecting a per-type
//! server response delay that scales the parse time iff the stall is
//! network-wait. Also audits whether external stylesheets are fetched eagerly
//! at parse in extraction mode (they should be lazy per the W423A directive).

use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::json;

use testkit::acceptance::{read_tree_cpu_ms, read_tree_mem};
use testkit::harness::{CdpClient, EngineProcess};
use testkit::scrape::{extraction_expr_for, wait_for_extraction};
use testkit::w434::{
    check_policy, eager_stylesheets, last_spans, prepare_fixtures, render_rollup,
    DelayCfg, ResourcePolicy, TimedReq, TimedServer, W434_FIXTURE_ROOT,
};

const MARKERS: &[(&str, &str)] = &[
    ("ecom", "ECOM-425-MARKER"),
    ("ecom_noimg", "ECOM-425-MARKER"),
    ("ecom_nocss", "ECOM-425-MARKER"),
    ("ecom64", "ECOM-425-MARKER"),
    ("large", "Python (programming language)"),
    ("large_noimg", "Python (programming language)"),
];

fn marker_for(fixture: &str) -> &'static str {
    MARKERS.iter().find(|(k, _)| *k == fixture).map(|(_, m)| *m).unwrap_or("MARKER")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    QuickJs,
    Jsc,
}

impl Backend {
    fn key(self) -> &'static str {
        match self {
            Self::QuickJs => "quickjs",
            Self::Jsc => "jsc",
        }
    }
    fn extra(self) -> Vec<&'static str> {
        match self {
            Self::QuickJs => Vec::new(),
            Self::Jsc => vec!["--js-backend", "jsc"],
        }
    }
}

#[derive(Debug, Clone)]
struct Case {
    label: String,
    fixture: String,
    backend: Backend,
    delay: DelayCfg,
    block_visual: bool,
    timeout: Duration,
}

#[derive(Debug, Clone)]
struct Row {
    label: String,
    backend: String,
    fixture: String,
    timed_out: bool,
    found: bool,
    nav_ms: f64,
    tte_ms: f64,
    cpu_ms: f64,
    rss_mb: f64,
    span_total: f64,
    span_sidefx: f64,
    span_starttok: f64,
    span_res_wait: f64,
    span_script_wait: f64,
    req_count: u64,
    req_bytes: u64,
    req_summary: String,
    css_count: u64,
    css_first_recv_ms: f64,
    img_count: u64,
    img_bytes: u64,
    media_count: u64,
    font_count: u64,
    reqs: Vec<TimedReq>,
}

fn free_port() -> Result<u16> {
    let l = TcpListener::bind(("127.0.0.1", 0))?;
    let p = l.local_addr()?.port();
    drop(l);
    Ok(p)
}

fn summarize(reqs: &[TimedReq]) -> String {
    let mut m: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for r in reqs {
        let e = m.entry(r.rtype.clone()).or_insert((0, 0));
        e.0 += 1;
        e.1 += r.bytes;
    }
    m.into_iter()
        .map(|(k, (n, b))| format!("{}={}/{}B", k, n, b))
        .collect::<Vec<_>>()
        .join(";")
}

async fn run_case(engine: &str, case: &Case) -> Result<Row> {
    let dir = Path::new(W434_FIXTURE_ROOT).join(&case.fixture);
    let server = TimedServer::start(&dir)?;
    server.set_delay(case.delay.clone());
    let url = server.url();
    let port = free_port()?;
    let mut envs: Vec<(&str, &str)> = vec![
        ("KYVELIX_EXTRACTION_MODE", "1"),
        ("KYVELIX_PERF_TIMING", "1"),
        ("KYVELIX_BOOT_PROFILE", "1"),
        ("KYVELIX_NET_TIMING", "1"),
    ];
    if case.block_visual {
        envs.push(("KYVELIX_BLOCK_VISUAL_RESOURCES", "1"));
    }
    let unset = if case.block_visual {
        vec![]
    } else {
        vec!["KYVELIX_BLOCK_VISUAL_RESOURCES"]
    };
    let extra = case.backend.extra();
    let t_spawn = Instant::now();
    let mut proc = EngineProcess::spawn_with_env(engine, port, &extra, &envs, &unset)?;
    let pid = proc.pid;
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
        server.reset();
        let _ = t_spawn; // setup measured implicitly via nav_send below
        let cpu_before = read_tree_cpu_ms(pid);
        let nav_send = Instant::now();
        let nav = cdp
            .call_collecting_events_split(
                "Page.navigate",
                json!({ "url": url }),
                Some(&session),
                case.timeout,
                Duration::from_millis(2000),
                &["Page.loadEventFired"],
            )
            .await;
        let (timed_out, nav_ms) = match nav {
            Ok(n) => {
                if let Some(err) = n.response.get("errorText") {
                    anyhow::bail!("Page.navigate error: {err}");
                }
                (false, n.response_after_ms)
            }
            Err(_) => (true, case.timeout.as_secs_f64() * 1000.0),
        };
        let mut tte_ms = 0.0;
        let mut found = false;
        if !timed_out {
            let expr = extraction_expr_for(marker_for(&case.fixture));
            let outcome = wait_for_extraction(
                &mut cdp,
                &session,
                &expr,
                nav_send,
                case.timeout,
                Duration::from_millis(2),
            )
            .await;
            tte_ms = outcome.ready_ms;
            found = outcome.found;
        }
        let cpu_after = read_tree_cpu_ms(pid);
        let mem = read_tree_mem(pid);
        // let trailing resource requests land
        tokio::time::sleep(Duration::from_millis(150)).await;
        let lines = proc.perf_lines();
        let spans = last_spans(&lines);
        let reqs = server.snapshot();
        let css: Vec<&TimedReq> = reqs.iter().filter(|r| r.rtype == "Stylesheet").collect();
        let img_count = reqs.iter().filter(|r| r.rtype == "Image").count() as u64;
        let img_bytes: u64 = reqs.iter().filter(|r| r.rtype == "Image").map(|r| r.bytes).sum();
        let media_count = reqs.iter().filter(|r| r.rtype == "Media").count() as u64;
        let font_count = reqs.iter().filter(|r| r.rtype == "Font").count() as u64;
        Ok::<Row, anyhow::Error>(Row {
            label: case.label.clone(),
            backend: case.backend.key().to_string(),
            fixture: case.fixture.clone(),
            timed_out,
            found,
            nav_ms,
            tte_ms,
            cpu_ms: (cpu_after - cpu_before).max(0.0),
            rss_mb: mem.rss_kb as f64 / 1024.0,
            span_total: *spans.get("total").unwrap_or(&0.0),
            span_sidefx: *spans.get("sidefx").unwrap_or(&0.0),
            span_starttok: *spans.get("starttok").unwrap_or(&0.0),
            span_res_wait: *spans.get("res_wait").unwrap_or(&0.0),
            span_script_wait: *spans.get("script_wait").unwrap_or(&0.0),
            req_count: reqs.len() as u64,
            req_bytes: reqs.iter().map(|r| r.bytes).sum(),
            req_summary: summarize(&reqs),
            css_count: css.len() as u64,
            css_first_recv_ms: css.first().map(|r| r.recv_ms()).unwrap_or(-1.0),
            img_count,
            img_bytes,
            media_count,
            font_count,
            reqs,
        })
    }
    .await;
    proc.kill();
    result
}

fn matrix(only: &str) -> Vec<Case> {
    let mk = |label: &str, fixture: &str, backend: Backend, delay: DelayCfg, block: bool, tmo_ms: u64| Case {
        label: label.to_string(),
        fixture: fixture.to_string(),
        backend,
        delay,
        block_visual: block,
        timeout: Duration::from_millis(tmo_ms),
    };
    let none = DelayCfg::default();
    let mut v = Vec::new();
    // The canonical 6-class reproduction of the W425A cliff.
    v.push(mk("ecom:baseline", "ecom", Backend::QuickJs, none.clone(), false, 160_000));
    v.push(mk("ecom:noimg", "ecom_noimg", Backend::QuickJs, none.clone(), false, 160_000));
    v.push(mk("ecom:visualblock", "ecom", Backend::QuickJs, none.clone(), true, 160_000));
    v.push(mk("ecom:jsc-baseline", "ecom", Backend::Jsc, none.clone(), false, 90_000));
    v.push(mk("ecom:jsc-noimg", "ecom_noimg", Backend::Jsc, none.clone(), false, 90_000));
    v.push(mk("large:baseline", "large", Backend::QuickJs, none.clone(), false, 120_000));
    v.push(mk("large:noimg", "large_noimg", Backend::QuickJs, none.clone(), false, 120_000));
    // RTT discriminator: 64 imgs instant vs +40 ms server delay.
    v.push(mk("ecom64:instant", "ecom64", Backend::QuickJs, none.clone(), false, 90_000));
    v.push(mk(
        "ecom64:imgdelay40",
        "ecom64",
        Backend::QuickJs,
        DelayCfg { image_ms: 40, ..DelayCfg::default() },
        false,
        150_000,
    ));
    // Full-ecom RTT discriminator: if the 900-`<img>` stall is network-wait,
    // a +10 ms image delay inflates parse; if CPU/GC it stays flat.
    v.push(mk(
        "ecom:imgdelay10",
        "ecom",
        Backend::QuickJs,
        DelayCfg { image_ms: 10, ..DelayCfg::default() },
        false,
        160_000,
    ));
    // Timeout reproduction: the exact W425A 30 s bound.
    v.push(mk("ecom:30s-bound", "ecom", Backend::QuickJs, none, false, 30_000));
    if only != "all" {
        v.retain(|c| c.label.contains(only) || c.fixture == only);
    }
    v
}

fn print_header() {
    println!("| case | backend | fixture | TO | found | nav | TTE | CPU | sidefx | starttok | res_wait | total | req | bytes | Img | Media | Font | CSS | css@ms | reqs |");
    println!("|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|");
}

fn print_row(r: &Row) {
    println!(
        "| {} | {} | {} | {} | {} | {:.0} | {:.0} | {:.0} | {:.1} | {:.1} | {:.1} | {:.1} | {} | {} | {} | {} | {} | {} | {:.1} | {} |",
        r.label,
        r.backend,
        r.fixture,
        if r.timed_out { "Y" } else { "-" },
        if r.found { "Y" } else { "-" },
        r.nav_ms,
        r.tte_ms,
        r.cpu_ms,
        r.span_sidefx,
        r.span_starttok,
        r.span_res_wait,
        r.span_total,
        r.req_count,
        r.req_bytes,
        r.img_count,
        r.media_count,
        r.font_count,
        r.css_count,
        r.css_first_recv_ms,
        r.req_summary
    );
}

fn parse_args() -> Result<(String, String, String)> {
    let mut engine = "/tmp/opencode/w434a-engine/kyvelix".to_string();
    let mut only = "all".to_string();
    let mut json_out = "/tmp/opencode/w434a-diag.json".to_string();
    let mut a = std::env::args().skip(1);
    while let Some(x) = a.next() {
        match x.as_str() {
            "--engine" => engine = a.next().context("--engine PATH")?,
            "--only" => only = a.next().context("--only substr")?,
            "--json" => json_out = a.next().context("--json PATH")?,
            "--help" | "-h" => {
                println!("kyvelix-w434 [--engine PATH] [--only substr] [--json PATH]");
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown arg {other}"),
        }
    }
    Ok((engine, only, json_out))
}

fn main() {
    let (engine, only, json_out) = match parse_args() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[w434] arg error: {e:#}");
            std::process::exit(2);
        }
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let res: Result<()> = rt.block_on(async {
        let keys = prepare_fixtures().context("prepare fixtures")?;
        println!("[w434] fixtures prepared: {}", keys.join(","));
        let cases = matrix(&only);
        print_header();
        let mut rows: Vec<Row> = Vec::new();
        for c in &cases {
            match run_case(&engine, c).await {
                Ok(r) => {
                    print_row(&r);
                    rows.push(r);
                }
                Err(e) => eprintln!("[w434] {} FAILED: {:#}", c.label, e),
            }
        }
        // Per-type request tables for the canonical ecom baseline and noimg.
        for r in &rows {
            if r.label == "ecom:baseline" || r.label == "ecom:noimg" || r.label == "large:baseline" {
                print!("{}", render_rollup(&r.label, &r.reqs));
            }
        }
        // W434A fix-spec policy check (expected to FAIL on the unfixed engine:
        // it documents the current eager image/media/font + eager stylesheet
        // loading and the large/ecom timeouts).
        println!("\n===== W434A EXTRACTION RESOURCE POLICY (fix spec) =====");
        let pol = ResourcePolicy::default();
        let mut violations = 0usize;
        for r in &rows {
            let eager = eager_stylesheets(&r.reqs, r.span_total);
            let mut p = pol.clone();
            // The harness never queries visibility; any stylesheet fetch is eager.
            p.max_parse_ms = 5_000.0;
            let vs = check_policy(&r.label, &r.reqs, r.span_total, r.timed_out, &p);
            for msg in &vs {
                println!("  VIOLATION {}", msg);
                violations += 1;
            }
            if !eager.is_empty() {
                println!(
                    "  EAGER-CSS {}: {} stylesheet(s) fetched during parse (first @{:.0}ms, parse end {:.0}ms)",
                    r.label,
                    eager.len(),
                    eager.first().map(|x| x.recv_ms()).unwrap_or(0.0),
                    r.span_total
                );
            }
        }
        println!("[w434] policy violations = {} | W434A_POLICY_DONE", violations);
        let doc = json!({ "label": "w434a", "engine": engine, "rows": rows.iter().map(|r| json!({
            "label": r.label, "backend": r.backend, "fixture": r.fixture, "timed_out": r.timed_out,
            "found": r.found, "nav_ms": r.nav_ms, "tte_ms": r.tte_ms, "cpu_ms": r.cpu_ms,
            "rss_mb": r.rss_mb, "sidefx": r.span_sidefx, "starttok": r.span_starttok,
            "res_wait": r.span_res_wait, "script_wait": r.span_script_wait, "total": r.span_total,
            "req": r.req_count, "bytes": r.req_bytes,
            "img": r.img_count, "img_bytes": r.img_bytes, "media": r.media_count, "font": r.font_count,
            "css": r.css_count, "css_first_recv_ms": r.css_first_recv_ms, "summary": r.req_summary
        })).collect::<Vec<_>>() });
        std::fs::write(&json_out, serde_json::to_string_pretty(&doc)?)?;
        println!("\n[w434] json={} | W434A_DIAG_DONE", json_out);
        Ok(())
    });
    if let Err(e) = res {
        eprintln!("[w434] ERROR: {e:#}");
        std::process::exit(2);
    }
}