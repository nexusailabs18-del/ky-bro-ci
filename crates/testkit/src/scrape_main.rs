//! kyvelix-scrape — KYVELIX-W375A scraping performance benchmark.
//!
//! Measures **time-to-correct-extraction** for one page on a fresh engine:
//!
//!   spawn -> CDP attach -> Page.navigate (fetch + commit + DCL + load)
//!         -> requested data present in the DOM (event-driven predicate)
//!
//! The clean metric stops the instant the extraction predicate returns true.
//! There is NO paint poll and NO fixed settle window on that path: a page
//! whose data is already present at the navigation response costs exactly one
//! `Runtime.evaluate` round trip after navigate.
//!
//! The old harness behaviour (body-child paint poll + 100 ms settle sleep) is
//! kept for reference under `--legacy-waits`; it is measured AFTER the clean
//! extraction time has already been recorded, so it can never inflate the
//! clean number.
//!
//! Usage (from the workspace root):
//!   kyvelix-scrape [--js-backend jsc|quickjs] [--runs 5]
//!                  [--url URL]...  (default: example.com, HN, wikipedia, github)
//!                  [--legacy-waits] [--extract EXPR] [--timeout-ms 30000]
//!                  [--poll-ms 2] [--port 9577] [--engine PATH]
//!                  [--label STR] [--json PATH]

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::json;

use testkit::engine_resolve;
use testkit::harness::{
    classify_engine_stack, find_burst_event, find_burst_lifecycle_event, read_rss_sample,
    spawn_engine, CdpClient, RssSample, ENGINE_PROBE_EXPR,
};
use testkit::scrape::{
    aggregate_scrape, extraction_expr_for, legacy_wait_for_paint, render_scrape_table,
    scrape_json, site_for_url, wait_for_extraction, ExtractionOutcome, ScrapeRun, ScrapeSite,
    DEFAULT_EXTRACT_POLL, DEFAULT_EXTRACT_TIMEOUT, LEGACY_SETTLE, SCRAPE_CORPUS,
};
use testkit::async_ready::{wait_for_ready_cached, wait_for_ready_js, ReadinessContract};

/// Distinct from phases (9571), breakdown (9574), baseline (9575), soak
/// (9555) and bench gate (9333), so concurrent runners never collide.
const DEFAULT_SCRAPE_CDP_PORT: u16 = 9577;

struct Config {
    urls: Vec<String>,
    runs: usize,
    cdp_port: u16,
    engine: Option<String>,
    js_backend: Option<String>,
    legacy_waits: bool,
    legacy_predicate: bool,
    native_ready: bool,
    marker: Option<String>,
    extract: Option<String>,
    timeout: Duration,
    poll: Duration,
    quiet_ms: u64,
    grace_ms: u64,
    label: String,
    json_out: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        let env_port = std::env::var("KYVELIX_SCRAPE_CDP_PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(DEFAULT_SCRAPE_CDP_PORT);
        Self {
            urls: SCRAPE_CORPUS.iter().map(|s| s.url.to_string()).collect(),
            runs: 5,
            cdp_port: env_port,
            engine: None,
            js_backend: Some("jsc".to_string()),
            legacy_waits: false,
            legacy_predicate: false,
            native_ready: true,
            marker: None,
            extract: None,
            timeout: DEFAULT_EXTRACT_TIMEOUT,
            poll: DEFAULT_EXTRACT_POLL,
            quiet_ms: testkit::async_ready::DEFAULT_QUIET_MS,
            grace_ms: testkit::async_ready::DEFAULT_QUIESCE_GRACE_MS,
            label: "scrape".to_string(),
            json_out: None,
        }
    }
}

const USAGE: &str = "\
 kyvelix-scrape — scraping time-to-correct-extraction benchmark (W375A)

  --url URL           page to measure (repeatable; default corpus:
                      example.com, news.ycombinator.com, wikipedia, github)
  --runs N            independent fresh-engine runs per URL (default 5)
  --js-backend KIND   spawn the engine with `--js-backend KIND`
                      (default jsc; use quickjs for comparison; empty = engine default)
  --legacy-waits      ALSO run the legacy paint poll + 100 ms settle window
                      after recording the clean extraction time (reference)
  --legacy-predicate  use the old title/body.textContent predicate (includes
                      script/style source text) instead of the W453A visible-
                      text + quiescence readiness contract
  --no-native-ready   force the W453A JS readiness contract (no native
                      Kyvelix.extract probe; default tries native first for
                      script-free pages, then falls back to JS)
  --marker STR        extraction marker for a custom --url (default: the
                      per-site corpus marker; empty = non-empty body text)
  --quiet-ms MS       DOM-quiet window after an observed mutation (default 20)
  --grace-ms MS       bounded wait after predicate true while async work is
                      pending (default 1000)
  --extract EXPR      custom JS predicate (single URL only); default is the
                      per-site marker predicate (title/body contains marker)
  --timeout-ms MS     extraction/navigation bound (default 30000)
  --poll-ms MS        predicate poll interval (default 2; first check is immediate)
  --port P            engine CDP port (default 9577, env KYVELIX_SCRAPE_CDP_PORT)
  --engine PATH       explicit engine binary (else resolved like every runner)
  --label STR         label printed above the table (default \"scrape\")
  --json PATH         write every run + aggregate as JSON
  --help, -h          this help";

fn parse_args() -> Result<Config> {
    let mut cfg = Config::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--url" => {
                let url = args.next().context("--url needs a URL")?;
                if cfg.urls.len() == SCRAPE_CORPUS.len()
                    && cfg
                        .urls
                        .iter()
                        .zip(SCRAPE_CORPUS.iter())
                        .all(|(a, b)| a == b.url)
                {
                    cfg.urls.clear();
                }
                cfg.urls.push(url);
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
            "--engine" => cfg.engine = Some(args.next().context("--engine needs a path")?),
            "--js-backend" => {
                let v = args.next().context("--js-backend needs a kind")?;
                cfg.js_backend = if v.is_empty() { None } else { Some(v) };
            }
            "--legacy-waits" => cfg.legacy_waits = true,
            "--legacy-predicate" => cfg.legacy_predicate = true,
            "--no-native-ready" => cfg.native_ready = false,
            "--marker" => cfg.marker = Some(args.next().context("--marker needs a string")?),
            "--quiet-ms" => {
                cfg.quiet_ms = args
                    .next()
                    .context("--quiet-ms needs a value")?
                    .parse::<u64>()
                    .context("--quiet-ms must be an integer")?;
            }
            "--grace-ms" => {
                cfg.grace_ms = args
                    .next()
                    .context("--grace-ms needs a value")?
                    .parse::<u64>()
                    .context("--grace-ms must be an integer")?;
            }
            "--extract" => cfg.extract = Some(args.next().context("--extract needs an expression")?),
            "--timeout-ms" => {
                let ms = args
                    .next()
                    .context("--timeout-ms needs a value")?
                    .parse::<u64>()
                    .context("--timeout-ms must be an integer")?;
                cfg.timeout = Duration::from_millis(ms.max(1));
            }
            "--poll-ms" => {
                let ms = args
                    .next()
                    .context("--poll-ms needs a value")?
                    .parse::<u64>()
                    .context("--poll-ms must be an integer")?;
                cfg.poll = Duration::from_millis(ms.max(1));
            }
            "--label" => cfg.label = args.next().context("--label needs a string")?,
            "--json" => cfg.json_out = Some(args.next().context("--json needs a path")?),
            "-h" | "--help" => {
                println!("{}", USAGE);
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument: {} (--help)", other),
        }
    }
    if cfg.extract.is_some() && cfg.urls.len() != 1 {
        anyhow::bail!("--extract requires exactly one --url");
    }
    Ok(cfg)
}

fn ensure_port_free(port: u16) -> Result<()> {
    match std::net::TcpListener::bind(("127.0.0.1", port)) {
        Ok(_) => Ok(()),
        Err(_) => anyhow::bail!(
            "port {} is already bound — a stale engine is likely still running \
             (find the PID with `ss -ltnp | grep :{}` and kill it)",
            port,
            port
        ),
    }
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
            Some(std::path::Path::new(engine_resolve::ENGINE_SOURCE_ROOT)),
            false,
        )?,
    };
    engine_resolve::announce(&resolution, "scrape");
    Ok(resolution.path.clone())
}

/// Drive one fresh engine through navigate → DCL → extraction ready.
async fn drive_run(
    binary: &str,
    cfg: &Config,
    site: &ScrapeSite,
    url: &str,
    marker: &str,
    expr: &str,
) -> Result<ScrapeRun> {
    ensure_port_free(cfg.cdp_port)?;
    let extra_args: Vec<&str> = match cfg.js_backend.as_deref() {
        Some(kind) => vec!["--js-backend", kind],
        None => Vec::new(),
    };
    let t_spawn = Instant::now();
    let mut proc = spawn_engine(binary, cfg.cdp_port, &extra_args)?;
    let pid = proc.pid;
    let boot_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;
    let ws_url = proc.ws_url.clone();

    let result = async {
        let mut cdp = CdpClient::connect(&ws_url)
            .await
            .context("connecting to the engine CDP WebSocket")?;
        for method in ["Runtime.enable", "Page.enable", "Log.enable"] {
            cdp.call(method, json!({}), None).await?;
        }
        let target: String = cdp
            .call("Target.createTarget", json!({ "url": "about:blank" }), None)
            .await?
            .get("targetId")
            .and_then(|t| t.as_str())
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
            .and_then(|s| s.as_str())
            .context("Target.attachToTarget returned no sessionId")?
            .to_string();
        cdp.call("Runtime.enable", json!({}), Some(&session)).await?;
        cdp.call("Page.enable", json!({}), Some(&session)).await?;

        // Page.navigate blocks until the engine commits (fetch + parse + JS +
        // DCL + load), and the lifecycle events arrive in its trailing burst.
        // `until` stops the read as soon as load lands — the quiet budget is
        // a bound, never a fixed wait on the critical path.
        let nav_send = Instant::now();
        let nav = cdp
            .call_collecting_events(
                "Page.navigate",
                json!({ "url": url }),
                Some(&session),
                cfg.timeout,
                &["Page.loadEventFired"],
            )
            .await?;
        if let Some(err) = nav.response.get("errorText") {
            anyhow::bail!("Page.navigate error: {}", err);
        }
        let navigate_ms = nav.response_after_ms;
        let dcl_ms = find_burst_event(&nav.events, "Page.domContentEventFired", Some(&session))
            .map(|ev| ev.arrived_after_ms)
            .unwrap_or(0.0);
        let load_ms = find_burst_event(&nav.events, "Page.loadEventFired", Some(&session))
            .map(|ev| ev.arrived_after_ms)
            .unwrap_or(0.0);
        let first_paint_ms =
            find_burst_lifecycle_event(&nav.events, "firstPaint", Some(&session))
                .map(|ev| ev.arrived_after_ms)
                .unwrap_or(0.0);

        // ---- CLEAN metric: stop the instant the requested data is present.
        // W453A default: visible-text predicate + quiescence contract (no
        // script/style source false positives; waits for pending timers/
        // fetches/DOM mutations with a bounded grace). `--legacy-predicate`
        // or a custom `--extract` expression keeps the old predicate path.
        let mut native_ready = false;
        let extraction = if cfg.legacy_predicate || cfg.extract.is_some() || marker.is_empty() {
            wait_for_extraction(&mut cdp, &session, expr, nav_send, cfg.timeout, cfg.poll).await
        } else {
            let contract = ReadinessContract {
                timeout: cfg.timeout,
                poll: cfg.poll,
                quiet_ms: cfg.quiet_ms,
                quiesce_grace_ms: cfg.grace_ms,
                ..ReadinessContract::default()
            };
            // KYVELIX-W469A: default = native readiness first (script-free
            // pages answer from the Rust arena via Kyvelix.extract, no
            // Runtime.evaluate materialization), W453A JS contract fallback.
            let out = if cfg.native_ready {
                let r = wait_for_ready_cached(&mut cdp, &session, marker, nav_send, &contract).await;
                native_ready = r.native_path;
                r.outcome
            } else {
                wait_for_ready_js(&mut cdp, &session, marker, nav_send, &contract).await
            };
            ExtractionOutcome {
                found: out.found,
                ready_ms: out.ready_ms,
                checks: out.checks,
                last: out.last.map(|s| s.pred),
            }
        };

        // ---- Legacy reference waits: recorded AFTER the clean time.
        let mut legacy_paint_ms = 0.0;
        let mut legacy_settle_ms = 0.0;
        if cfg.legacy_waits {
            legacy_paint_ms = legacy_wait_for_paint(
                &mut cdp,
                &session,
                nav_send,
                cfg.timeout,
                cfg.poll,
            )
            .await;
            let t_settle = Instant::now();
            tokio::time::sleep(LEGACY_SETTLE).await;
            legacy_settle_ms = t_settle.elapsed().as_secs_f64() * 1000.0;
        }
        let legacy_total_ms = if cfg.legacy_waits {
            nav_send.elapsed().as_secs_f64() * 1000.0
        } else {
            0.0
        };

        // The caught-property stack probe is the expensive harness
        // fingerprint (~260 ms on JSC). It is deliberately AFTER the clean
        // extraction time has been recorded so backend detection can never
        // inflate the measurement.
        let probe = cdp
            .call(
                "Runtime.evaluate",
                json!({ "expression": ENGINE_PROBE_EXPR, "returnByValue": true }),
                Some(&session),
            )
            .await?;
        let stack = probe
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let detected = classify_engine_stack(stack);

        Ok::<ScrapeRun, anyhow::Error>(ScrapeRun {
            site: site.name.to_string(),
            url: url.to_string(),
            backend_requested: cfg.js_backend.clone().unwrap_or_default(),
            detected,
            boot_ms,
            navigate_ms,
            dcl_ms,
            load_ms,
            first_paint_ms,
            extraction_ms: extraction.ready_ms,
            extraction_found: extraction.found,
            extraction_checks: extraction.checks,
            native_ready,
            legacy_waits: cfg.legacy_waits,
            legacy_paint_ms,
            legacy_settle_ms,
            legacy_total_ms,
            rss_kb: 0,
        })
    }
    .await;

    let rss = read_rss_sample(pid).unwrap_or(RssSample::default());
    proc.kill();
    let mut run = result?;
    run.rss_kb = rss.rss_kb;
    Ok(run)
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[scrape] argument error: {}\n{}", e, USAGE);
            std::process::exit(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[scrape] failed to build tokio runtime: {}", e);
            std::process::exit(2);
        }
    };
    match runtime.block_on(run(cfg)) {
        Ok(all_found) => std::process::exit(if all_found { 0 } else { 1 }),
        Err(e) => {
            eprintln!("[scrape] ERROR: {:#}", e);
            std::process::exit(2);
        }
    }
}

async fn run(cfg: Config) -> Result<bool> {
    let binary = resolve_binary(&cfg)?;
    println!(
        "[scrape] W375A time-to-correct-extraction | engine {} | backend {} | runs {} | legacy-waits {} | corpus {} site(s)",
        binary,
        cfg.js_backend.as_deref().unwrap_or("(engine default)"),
        cfg.runs,
        if cfg.legacy_waits { "ON" } else { "OFF" },
        cfg.urls.len()
    );
    println!(
        "[scrape] clean metric = nav send -> requested data present (predicate true), NO paint poll, NO settle window"
    );
    let mut runs: Vec<ScrapeRun> = Vec::with_capacity(cfg.urls.len() * cfg.runs);
    for url in &cfg.urls {
        let site = site_for_url(url);
        let marker_owned: String = cfg
            .marker
            .clone()
            .unwrap_or_else(|| site.marker.to_string());
        let expr = match &cfg.extract {
            Some(e) => e.clone(),
            None if !marker_owned.is_empty() => extraction_expr_for(&marker_owned),
            None => testkit::scrape::DEFAULT_EXTRACTION_EXPR.to_string(),
        };
        let marker: &str = if cfg.extract.is_some() { "" } else { &marker_owned };
        for i in 1..=cfg.runs {
            match drive_run(&binary, &cfg, &site, url, marker, &expr).await {
                Ok(run) => {
                    println!(
                        "[scrape] {:<20} run {}/{} | {} | nav {:>7.1} ms | DCL {:>7.1} | extract {:>7.1} ms (+{:.1} post-DCL, {} check{}, {}) | legacy total {:>7.1} | RSS {:.1} MB",
                        run.site,
                        i,
                        cfg.runs,
                        run.detected,
                        run.navigate_ms,
                        run.dcl_ms,
                        run.extraction_ms,
                        run.post_dcl_ms(),
                        run.extraction_checks,
                        if run.extraction_checks == 1 { "" } else { "s" },
                        if run.native_ready { "native" } else { "js" },
                        run.legacy_total_ms,
                        run.rss_kb as f64 / 1024.0,
                    );
                    runs.push(run);
                }
                Err(e) => {
                    eprintln!("[scrape] {} run {}/{} FAILED: {:#}", site.name, i, cfg.runs, e);
                }
            }
        }
    }

    let aggs = aggregate_scrape(&runs);
    println!();
    println!("===== SCRAPE TIME-TO-EXTRACTION ({}) — QuickJS vs JSC =====", cfg.label);
    print!("{}", render_scrape_table(&aggs));
    if let Some(path) = &cfg.json_out {
        let doc = scrape_json(&cfg.label, &runs, &aggs);
        std::fs::write(path, serde_json::to_string_pretty(&doc)?)
            .with_context(|| format!("writing JSON to {}", path))?;
        println!("json: {}", path);
    }
    let all_found = !runs.is_empty() && runs.iter().all(|r| r.extraction_found);
    println!(
        "[scrape] {} run(s), {} extracted, {} failed | verdict {}",
        runs.len(),
        runs.iter().filter(|r| r.extraction_found).count(),
        runs.iter().filter(|r| !r.extraction_found).count(),
        if all_found { "PASS" } else { "FAIL" }
    );
    Ok(all_found)
}
