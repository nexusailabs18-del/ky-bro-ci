//! kyvelix-breakdown — the five-way decomposition of one page's js-labelled
//! interval (KYVELIX-W342A).
//!
//! The W338A `kyvelix-phases --traffic` run reports the js-engine bucket as
//! ONE number per page. This binary re-measures the same page with the same
//! instrumentation (`KYVELIX_PERF_TIMING`, `KYVELIX_BOOT_PROFILE`,
//! `KYVELIX_NET_TIMING` and a 500 µs `CpuTracer` sampling the engine's
//! `/proc/<pid>/stat` utime+stime) and then splits that number into the five
//! things it conflates:
//!
//!   actual JS CPU     — tracer CPU inside the `js:*` spans
//!   Rust callback CPU — tracer CPU inside the `rust:*` spans overlapping them
//!   network blocking  — `[net]` per-fetch durations the scripts waited on
//!   timer waiting     — non-CPU wall of the timer/poll layers (`js:dclPump`,
//!                       `rust:loadEventTail`, `rust:firstPaint`, frame wait)
//!   lock contention   — the residual idle the evidence cannot explain
//!
//! Every bucket prints its own evidence line and whether it was measured or
//! inferred, and the buckets tile the window exactly (the table prints `GAP`
//! if they ever stop doing so). The live-network case (news.ycombinator.com)
//! is the whole point, so `--url` defaults to it and `--runs` takes the
//! median of independent fresh-engine runs.
//!
//! Usage (from the workspace root):
//!   kyvelix-breakdown [--url https://news.ycombinator.com] [--runs 3]
//!                    [--port 9574] [--engine /path/to/kyvelix]
//!                    [--js-backend jsc] [--json breakdown.json]
//!
//! Env: WPT_ENGINE_BIN (engine pin), WPT_ENGINE_VLIMIT_KB,
//! KYVELIX_BREAKDOWN_CDP_PORT (port default).

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::json;

use testkit::breakdown::{
    breakdown_js_window, breakdown_json, js_window, median_breakdown, render_breakdown_table,
    JsBreakdown, LayerSpan,
};
use testkit::engine_resolve;
use testkit::harness::{
    attribute_traffic_rows, class_for_layer, overhead_segments, CpuAttribution, CpuPoint,
    CpuSample, CpuTracer, NetFetch, OverheadSegment, OverheadTimeline, PhaseSample, RssSample,
    parse_net_fetch, parse_perf_commit, read_cpu_sample, read_rss_sample, render_phase_table,
    render_traffic_table, spawn_engine, summarize_net_requests, BurstEvent, CdpClient,
    CPU_SAMPLE_INTERVAL, ENGINE_PROBE_EXPR, epoch_us_now, find_burst_event,
    find_burst_lifecycle_event, truncate_url,
};

/// The page the wave is about.
const DEFAULT_URL: &str = "https://news.ycombinator.com/";

/// Distinct from the phases (9571), bench-gate (9333), soak (9555) and
/// baseline (9575) ports, so a concurrent runner cannot collide.
const DEFAULT_CDP_PORT: u16 = 9574;

/// The same 100 ms settle `kyvelix-phases` uses, so the W338A traffic rows
/// stay row-for-row comparable with the `--traffic` output. It sits after the
/// load event and outside the js-labelled window, so it cannot leak into the
/// decomposition.
const SETTLE: Duration = Duration::from_millis(100);

/// The navigate burst's quiet window: the bound on how long the read keeps
/// waiting for a frame when the terminal event has not arrived. It is a
/// BOUND, never a wait on the critical path — the read stops the instant
/// `Page.loadEventFired` lands, so a fast page costs 0 ms here. It must
/// exceed a live page's navigate RTT: HN's document fetch alone is ~1 s and
/// the engine answers `Page.navigate` only after the commit, so the W338A
/// default of 250 ms makes a live page look wedged (measured: a 3 s window
/// still fails on HN, 30 s passes with the run finishing in ~4 s).
const QUIET: Duration = Duration::from_secs(30);

struct Config {
    urls: Vec<String>,
    runs: usize,
    cdp_port: u16,
    engine: Option<String>,
    js_backend: Option<String>,
    json_out: Option<std::path::PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            urls: vec![DEFAULT_URL.to_string()],
            runs: 3,
            cdp_port: std::env::var("KYVELIX_BREAKDOWN_CDP_PORT")
                .ok()
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(DEFAULT_CDP_PORT),
            engine: None,
            js_backend: None,
            json_out: None,
        }
    }
}

const USAGE: &str = "\
  kyvelix-breakdown — the five-way decomposition of the js-labelled interval
                    (KYVELIX-W342A)

   --url URL           page to navigate (repeatable; default news.ycombinator.com)
   --runs N            independent fresh-engine runs per URL (median reported;
                       default 3, must be >= 1)
   --port P            engine CDP port (default 9574)
   --engine PATH       explicit engine binary (else resolved like every runner)
   --js-backend KIND   extra engine `--js-backend` flag (default: engine default)
   --json PATH         write the per-run + median breakdown JSON there
";

fn parse_args() -> Result<Config> {
    let mut cfg = Config::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--url" => {
                let v = args.next().context("--url needs a value")?;
                if cfg.urls.len() == 1 && cfg.urls[0] == DEFAULT_URL {
                    cfg.urls = vec![v];
                } else {
                    cfg.urls.push(v);
                }
            }
            "--runs" => {
                let v = args.next().context("--runs needs a value")?;
                cfg.runs = v
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n >= 1)
                    .context("--runs must be a positive integer")?;
            }
            "--port" => {
                cfg.cdp_port = args
                    .next()
                    .context("--port needs a value")?
                    .parse::<u16>()
                    .context("--port is not a port")?;
            }
            "--engine" => cfg.engine = Some(args.next().context("--engine needs a value")?),
            "--js-backend" => {
                cfg.js_backend = Some(args.next().context("--js-backend needs a value")?)
            }
            "--json" => {
                cfg.json_out = Some(args.next().context("--json needs a value")?.into())
            }
            "-h" | "--help" => {
                println!("{}", USAGE);
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument {} — see --help", other),
        }
    }
    Ok(cfg)
}

fn resolve_binary(cfg: &Config) -> Result<String> {
    let resolution = match cfg.engine.as_deref() {
        Some(path) => {
            let meta = std::fs::metadata(path)
                .with_context(|| format!("--engine {} does not exist", path))?;
            engine_resolve::EngineResolution {
                path: path.to_string(),
                source: engine_resolve::EngineSource::EnvPin,
                mtime: meta.modified().ok(),
                size_bytes: Some(meta.len()),
                newest_source_mtime: None,
            }
        }
        None => engine_resolve::resolve_engine_binary(
            engine_resolve::engine_env_pin().as_deref(),
            &engine_resolve::engine_candidate_paths(),
            Some(Path::new(engine_resolve::ENGINE_SOURCE_ROOT)),
            false,
        )?,
    };
    engine_resolve::announce(&resolution, "breakdown");
    Ok(resolution.path.clone())
}

/// The evidence one fresh-engine run produced.
struct RunEvidence {
    navigate_rtt_ms: f64,
    commit_ms: f64,
    rows: Vec<testkit::harness::TrafficRow>,
    net_fetches: Vec<NetFetch>,
    net_requests: usize,
    samples: Vec<PhaseSample>,
    final_rss_kb: u64,
    run_cpu_ms: f64,
    run_utime_ms: f64,
    breakdown: JsBreakdown,
    missing: Vec<&'static str>,
    detected: &'static str,
}

/// One page's full run: spawn a FRESH engine, drive one tab through the
/// lifecycle, kill the engine. Same shape as `kyvelix-phases --overhead`, so
/// the traffic rows are directly comparable with the W338A output.
async fn drive_page(binary: &str, cfg: &Config, url: &str) -> Result<RunEvidence> {
    // KYVELIX-WKA62: reuse-aware, bounded wait instead of a plain std bind —
    // the previous page's engine can leave a TIME_WAIT residue on the port.
    match testkit::port_guard::wait_listenable(cfg.cdp_port, testkit::port_guard::release_budget()).await
    {
        Ok(_) => {}
        Err(testkit::port_guard::PortBusy::InUse) => {
            let who = testkit::port_guard::find_listener(cfg.cdp_port)
                .map(|h| h.describe())
                .unwrap_or_else(|| "an unidentified process".to_string());
            anyhow::bail!("port {} is held by {}", cfg.cdp_port, who);
        }
        Err(e) => anyhow::bail!("port {} unusable: {}", cfg.cdp_port, e),
    }

    let extra_args: Vec<&str> = match cfg.js_backend.as_deref() {
        Some(kind) => vec!["--js-backend", kind],
        None => Vec::new(),
    };
    let t_spawn = Instant::now();
    let mut proc = spawn_engine(binary, cfg.cdp_port, &extra_args)?;
    let pid = proc.pid;
    let spawn_epoch_us = proc.spawn_epoch_us;
    let boot_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;
    // Seeded before the tracer starts so the boot window (exec + dynamic link
    // + runtime init) has a covering pair — the W338A rule.
    let boot_cpu = read_cpu_sample(pid);
    let boot_cpu_epoch_us = epoch_us_now();
    let tracer = CpuTracer::start(pid, CPU_SAMPLE_INTERVAL);

    let ws_url = proc.ws_url.clone();
    let outcome = drive_tab(pid, &ws_url, t_spawn, url).await;

    // Sample BEFORE the kill: /proc/<pid> disappears with the process.
    let final_sample = read_rss_sample(pid).unwrap_or(RssSample {
        rss_kb: 0,
        hwm_kb: 0,
    });
    let perf_lines = proc.perf_lines();
    let mut series: Vec<CpuPoint> = vec![CpuPoint {
        epoch_us: spawn_epoch_us,
        cpu: CpuSample::default(),
    }];
    if let Some(cpu) = boot_cpu {
        series.push(CpuPoint {
            epoch_us: boot_cpu_epoch_us,
            cpu,
        });
    }
    series.extend(tracer.stop());
    proc.kill();

    let outcome = outcome?;
    let commit = perf_lines
        .iter()
        .rev()
        .find_map(|l| {
            let c = parse_perf_commit(l)?;
            (c.url == url).then_some(c)
        })
        .or_else(|| perf_lines.iter().rev().find_map(|l| parse_perf_commit(l)));
    let net_fetches: Vec<NetFetch> = perf_lines
        .iter()
        .filter_map(|l| parse_net_fetch(l))
        .collect();
    let net_requests = summarize_net_requests(&outcome.events).requests;
    let detected = outcome.detected;

    let cpu = CpuAttribution::new(series, spawn_epoch_us);
    let sample_interval_ms = CPU_SAMPLE_INTERVAL.as_secs_f64() * 1000.0;
    let run_cpu_ms = cpu.total_ms();
    let run_utime_ms = cpu.series.last().map(|p| p.cpu.user_ms).unwrap_or(0.0);

    let sample_ms = |phase: &str| {
        outcome
            .samples
            .iter()
            .find(|s| s.phase == phase)
            .map(|s| s.elapsed_ms)
            .unwrap_or(0.0)
    };
    let sample_rss_mb = |phase: &str| {
        outcome
            .samples
            .iter()
            .find(|s| s.phase == phase)
            .map(|s| s.rss_kb as f64 / 1024.0)
            .unwrap_or(0.0)
    };
    let timeline = OverheadTimeline {
        boot_ms,
        cdp_connect_ms: outcome.cdp_connect_ms,
        cdp_enable_ms: outcome.cdp_enable_ms,
        cdp_create_ms: outcome.cdp_create_ms,
        cdp_attach_ms: outcome.cdp_attach_ms,
        cdp_probe_ms: outcome.cdp_probe_ms,
        navigate_rtt_ms: outcome.navigate_rtt_ms,
        commit_ms: commit.as_ref().map(|c| c.total_ms).unwrap_or(0.0),
        load_event_ms: sample_ms("loadEventFired"),
        first_paint_ms: sample_ms("firstPaint"),
        settled_ms: sample_ms("settled"),
    };
    let rss_at = |phase: &str| sample_rss_mb(phase);
    let rows = attribute_traffic_rows(&timeline, commit.as_ref(), rss_at, &cpu);
    // The spans come from the same segments the rows do, so a span's window
    // bounds and the row's CPU delta are two views of one timeline slice.
    let segments: Vec<OverheadSegment> = overhead_segments(&timeline, commit.as_ref(), rss_at);
    let spans: Vec<LayerSpan> = segments
        .iter()
        .map(|s| LayerSpan {
            layer: s.layer,
            from_ms: s.from_ms,
            to_ms: s.to_ms,
            cpu_ms: cpu.cpu_ms(s.from_ms, s.to_ms),
            class: class_for_layer(s.layer, s.category),
        })
        .collect();

    // Only foreground fetches are blocking the load; background/prefetch
    // fetches the page kicked off are not on the critical path.
    let net_ms: Vec<f64> = net_fetches
        .iter()
        .filter(|f| !f.background)
        .map(|f| f.ms)
        .collect();
    let breakdown = breakdown_js_window(
        &spans,
        &net_ms,
        net_requests,
        commit.as_ref(),
        testkit::breakdown::js_window(&spans),
        sample_interval_ms,
    );

    Ok(RunEvidence {
        navigate_rtt_ms: timeline.navigate_rtt_ms,
        commit_ms: timeline.commit_ms,
        rows,
        net_fetches,
        net_requests,
        samples: outcome.samples,
        final_rss_kb: final_sample.rss_kb,
        run_cpu_ms,
        run_utime_ms,
        breakdown,
        missing: outcome.missing,
        detected,
    })
}

struct DriveOutcome {
    samples: Vec<PhaseSample>,
    events: Vec<BurstEvent>,
    navigate_rtt_ms: f64,
    cdp_connect_ms: f64,
    cdp_enable_ms: f64,
    cdp_create_ms: f64,
    cdp_attach_ms: f64,
    cdp_probe_ms: f64,
    missing: Vec<&'static str>,
    detected: &'static str,
}

async fn drive_tab(
    pid: u32,
    ws_url: &str,
    epoch: Instant,
    url: &str,
) -> Result<DriveOutcome> {
    let mut samples: Vec<PhaseSample> = Vec::with_capacity(9);
    let rss = |pid: u32| read_rss_sample(pid).map(|s| s.rss_kb).unwrap_or(0);
    let cpu = |pid: u32| read_cpu_sample(pid).map(|c| c.total_ms()).unwrap_or(0.0);
    let push = |phase: &'static str, at: Instant, samples: &mut Vec<PhaseSample>| {
        samples.push(PhaseSample {
            phase,
            elapsed_ms: at.saturating_duration_since(epoch).as_secs_f64() * 1000.0,
            delta_ms: 0.0,
            rss_kb: rss(pid),
            cpu_ms: cpu(pid),
        });
    };

    let t_connect = Instant::now();
    let mut cdp = CdpClient::connect(ws_url)
        .await
        .context("connecting to the engine CDP WebSocket")?;
    let cdp_connect_ms = t_connect.elapsed().as_secs_f64() * 1000.0;

    let t_enable = Instant::now();
    for method in ["Runtime.enable", "Page.enable", "Log.enable"] {
        cdp.call(method, json!({}), None).await?;
    }
    let cdp_enable_ms = t_enable.elapsed().as_secs_f64() * 1000.0;

    let t_create = Instant::now();
    let target: String = cdp
        .call("Target.createTarget", json!({ "url": "about:blank" }), None)
        .await?
        .get("targetId")
        .and_then(|t| t.as_str())
        .context("Target.createTarget returned no targetId")?
        .to_string();
    let cdp_create_ms = t_create.elapsed().as_secs_f64() * 1000.0;
    push("createTarget", Instant::now(), &mut samples);

    let t_attach = Instant::now();
    let session: String = cdp
        .call(
            "Target.attachToTarget",
            json!({ "targetId": target, "flatten": true }),
            None,
        )
        .await?
        .get("sessionId")
        .and_then(|s| s.as_str())
        .context("Target.attachToTarget returned no sessionId")?
        .to_string();
    let cdp_attach_ms = t_attach.elapsed().as_secs_f64() * 1000.0;
    push("attachToTarget", Instant::now(), &mut samples);

    cdp.call("Runtime.enable", json!({}), Some(&session)).await?;
    cdp.call("Page.enable", json!({}), Some(&session)).await?;

    // One caught property read: the stack format names the JS engine that
    // actually served the page, so a silently-fallen-back backend is visible.
    let t_probe = Instant::now();
    let probe = cdp
        .call(
            "Runtime.evaluate",
            json!({ "expression": ENGINE_PROBE_EXPR, "returnByValue": true }),
            Some(&session),
        )
        .await?;
    let cdp_probe_ms = t_probe.elapsed().as_secs_f64() * 1000.0;
    let stack = probe
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let detected = testkit::harness::classify_engine_stack(stack);
    push("engineProbe", Instant::now(), &mut samples);

    let nav_send = Instant::now();
    let nav = cdp
        .call_collecting_events(
            "Page.navigate",
            json!({ "url": url }),
            Some(&session),
            QUIET,
            &[
                "Page.frameStartedLoading",
                "Page.domContentEventFired",
                "Page.loadEventFired",
            ],
        )
        .await?;
    if let Some(err) = nav.response.get("errorText") {
        anyhow::bail!("Page.navigate error: {}", err);
    }
    let nav_response_at = nav_send + Duration::from_secs_f64(nav.response_after_ms / 1000.0);
    push("navigate", nav_response_at, &mut samples);

    let mut missing: Vec<&'static str> = Vec::new();
    for (phase, method) in [
        ("frameStartedLoading", "Page.frameStartedLoading"),
        ("domContentLoaded", "Page.domContentEventFired"),
        ("loadEventFired", "Page.loadEventFired"),
    ] {
        match find_burst_event(&nav.events, method, Some(&session)) {
            Some(ev) => {
                let at = nav_send + Duration::from_secs_f64(ev.arrived_after_ms / 1000.0);
                push(phase, at, &mut samples);
            }
            None => missing.push(phase),
        }
    }
    if let Some(ev) = find_burst_lifecycle_event(&nav.events, "firstPaint", Some(&session)) {
        let at = nav_send + Duration::from_secs_f64(ev.arrived_after_ms / 1000.0);
        push("firstPaint", at, &mut samples);
    } else {
        missing.push("firstPaint");
    }

    tokio::time::sleep(SETTLE).await;
    push("settled", Instant::now(), &mut samples);

    Ok(DriveOutcome {
        samples,
        events: nav.events,
        navigate_rtt_ms: nav.response_after_ms,
        cdp_connect_ms,
        cdp_enable_ms,
        cdp_create_ms,
        cdp_attach_ms,
        cdp_probe_ms,
        missing,
        detected,
    })
}

async fn run(cfg: Config) -> Result<()> {
    let binary = resolve_binary(&cfg)?;
    println!(
        "[breakdown] KYVELIX-W342A — js-labelled interval decomposition, engine {}, {} run(s) per url",
        binary, cfg.runs
    );
    let mut docs = Vec::new();
    for url in &cfg.urls {
        let mut runs: Vec<RunEvidence> = Vec::with_capacity(cfg.runs);
        for i in 1..=cfg.runs {
            let label = format!("{}#{}", truncate_url(url, 24), i);
            println!();
            println!("===== RUN {} / {} — {} =====", i, cfg.runs, label);
            let ev = drive_page(&binary, &cfg, url).await?;
            let fg_ms: f64 = ev
                .net_fetches
                .iter()
                .filter(|f| !f.background)
                .map(|f| f.ms)
                .sum();
            println!("js engine served:  {}", ev.detected);
            print!("{}", render_phase_table(&ev.samples));
            println!(
                "navigate rtt {:.1} ms | [perf] commit {:.1} ms | [net] {} fetch(es) {:.1} ms | Network.* {} request(s) | engine CPU {:.1} ms ({:.1} ms utime) | RSS {:.1} MB",
                ev.navigate_rtt_ms,
                ev.commit_ms,
                ev.net_fetches.len(),
                fg_ms,
                ev.net_requests,
                ev.run_cpu_ms,
                ev.run_utime_ms,
                ev.final_rss_kb as f64 / 1024.0,
            );
            print!("{}", render_traffic_table(&ev.rows));
            println!(
                "===== JS-WINDOW BREAKDOWN (run {}) — {} =====",
                i,
                if ev.breakdown.window_ms > 0.0 {
                    format!("{:.1} ms of js-labelled wall", ev.breakdown.window_ms)
                } else {
                    "no js-labelled time attributed".to_string()
                }
            );
            print!("{}", render_breakdown_table(&ev.breakdown));
            if !ev.missing.is_empty() {
                println!("missing phases:     {}", ev.missing.join(", "));
            }
            runs.push(ev);
        }
        let all: Vec<JsBreakdown> = runs.iter().map(|r| r.breakdown.clone()).collect();
        println!();
        println!(
            "===== MEDIAN BREAKDOWN — {} ({} runs) =====",
            truncate_url(url, 32),
            cfg.runs
        );
        match median_breakdown(&all) {
            Some(med) => print!("{}", render_breakdown_table(&med)),
            None => println!("(no runs produced a js-labelled interval)"),
        }
        docs.push(json!({
            "url": url,
            "runs": runs.iter().map(|r| breakdown_json(&r.breakdown)).collect::<Vec<_>>(),
            "median": median_breakdown(&all).as_ref().map(breakdown_json),
        }));
    }
    if let Some(path) = &cfg.json_out {
        let doc = json!({ "wave": "KYVELIX-W342A", "pages": docs });
        std::fs::write(path, serde_json::to_string_pretty(&doc)?)
            .with_context(|| format!("writing the JSON to {}", path.display()))?;
        println!("json:               {}", path.display());
    }
    Ok(())
}

fn main() {
    // Set before the runtime exists: the engine inherits the environment and
    // prints its own intra-commit `[perf]` marks and `[net]` lines when these
    // are set. They are read-only engine probes (no behaviour change).
    std::env::set_var("KYVELIX_PERF_TIMING", "1");
    std::env::set_var("KYVELIX_BOOT_PROFILE", "1");
    std::env::set_var("KYVELIX_NET_TIMING", "1");
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[breakdown] argument error: {}\n{}", e, USAGE);
            std::process::exit(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[breakdown] failed to build the tokio runtime: {}", e);
            std::process::exit(2);
        }
    };
    match runtime.block_on(run(cfg)) {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            eprintln!("[breakdown] ERROR: {:#}", e);
            std::process::exit(1);
        }
    }
}