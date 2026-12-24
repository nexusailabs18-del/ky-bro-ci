//! kyvelix-acceptance — KYVELIX-W384A sprint acceptance.
//!
//! Three jobs in one binary, all driving the same structured extraction
//! expression (`testkit::acceptance::STRUCTURED_EXPR`):
//!
//! 1. **Parity** — title, `a[href]` count and normalised text FNV-1a hash on
//!    example.com / news.ycombinator.com / www.wikipedia.org, comparing JSC,
//!    QuickJS and native Chrome-for-Testing 131.
//! 2. **Single-page runs** — fresh process per run, median/p95 TTE, RSS, PSS
//!    and CPU (utime+stime from `/proc`), plus jobs/sec.
//! 3. **Concurrent tabs** — 1 and 20 tabs, each on its own CDP connection so
//!    the navigations actually overlap; wall time, jobs/sec and tree
//!    RSS/PSS/CPU.
//!
//! Usage:
//!   kyvelix-acceptance [--engine PATH] [--chrome PATH]
//!                      [--targets jsc,quickjs,chrome]
//!                      [--sites example,hn,wiki]
//!                      [--runs 5] [--tabs 1,20]
//!                      [--mode all|runs|batches]
//!                      [--timeout-ms 30000] [--poll-ms 2]
//!                      [--port-base 9600] [--json PATH]

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::future::join_all;
use serde::Serialize;
use serde_json::{json, Value};

use testkit::acceptance::{
    cpu_pct, jobs_per_sec_batch, jobs_per_sec_one, navigate_and_extract, open_tab,
    read_tree_cpu_ms, read_tree_mem, run_tab_batch, site_for_key, spawn_target, Structured,
    Target, SITES,
};
use testkit::engine_resolve;
use testkit::harness::{percentile_f64, CdpClient};

const DEFAULT_CHROME: &str = "/mnt/temp/chrome-for-testing/chrome-linux64/chrome";

struct Config {
    engine: Option<String>,
    chrome: String,
    targets: Vec<Target>,
    sites: Vec<testkit::acceptance::Site>,
    batch_sites: Vec<testkit::acceptance::Site>,
    runs: usize,
    tabs: Vec<usize>,
    mode: String,
    timeout: Duration,
    poll: Duration,
    port_base: u16,
    json_out: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            engine: None,
            chrome: DEFAULT_CHROME.to_string(),
            targets: vec![Target::Jsc, Target::QuickJs, Target::Chrome],
            sites: SITES.to_vec(),
            batch_sites: SITES.to_vec(),
            runs: 5,
            tabs: vec![1, 20],
            mode: "all".to_string(),
            timeout: Duration::from_millis(30_000),
            poll: Duration::from_millis(2),
            port_base: 9600,
            json_out: None,
        }
    }
}

const USAGE: &str = "\
kyvelix-acceptance — KYVELIX-W384A extraction parity + matched Chrome comparison

  --engine PATH        kyvelix engine binary (default: resolved like testkit runners)
  --chrome PATH        Chrome-for-Testing binary (default: /mnt/temp/chrome-for-testing/chrome-linux64/chrome)
  --targets LIST       comma list: jsc,quickjs,chrome (default all three)
  --sites LIST         comma list: example,hn,wiki (default all three)
  --batch-sites LIST   sites round-robined across concurrent tabs (default all three)
  --runs N             fresh-process runs per site per target (default 5)
  --tabs LIST          concurrent-tab counts for batch mode (default 1,20)
  --mode MODE          all | runs | batches (default all)
  --timeout-ms MS      per-extraction timeout (default 30000)
  --poll-ms MS         structured-expression poll interval (default 2)
  --port-base P        first CDP port to try (default 9600)
  --json PATH          write the full JSON document
  -h, --help";

fn parse_list<T>(s: &str, parse: impl Fn(&str) -> Option<T>, what: &str) -> Result<Vec<T>> {
    let mut out = Vec::new();
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        out.push(parse(part).with_context(|| format!("bad {what} entry: {part}"))?);
    }
    if out.is_empty() {
        anyhow::bail!("--{what} list is empty");
    }
    Ok(out)
}

fn parse_args() -> Result<Config> {
    let mut cfg = Config::default();
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        let need = |i: usize| -> Result<&str> {
            args.get(i + 1)
                .map(String::as_str)
                .context(format!("{} needs a value", args[i]))
        };
        match args[i].as_str() {
            "--engine" => {
                cfg.engine = Some(need(i)?.to_string());
                i += 2;
            }
            "--chrome" => {
                cfg.chrome = need(i)?.to_string();
                i += 2;
            }
            "--targets" => {
                cfg.targets = parse_list(need(i)?, Target::parse, "targets")?;
                i += 2;
            }
            "--sites" => {
                cfg.sites = parse_list(need(i)?, site_for_key, "sites")?;
                i += 2;
            }
            "--batch-sites" => {
                cfg.batch_sites = parse_list(need(i)?, site_for_key, "batch-sites")?;
                i += 2;
            }
            "--runs" => {
                cfg.runs = need(i)?
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n >= 1)
                    .context("--runs must be >= 1")?;
                i += 2;
            }
            "--tabs" => {
                cfg.tabs = parse_list(
                    need(i)?,
                    |p| p.parse::<usize>().ok().filter(|n| *n >= 1),
                    "tabs",
                )?;
                i += 2;
            }
            "--mode" => {
                cfg.mode = need(i)?.to_string();
                if !matches!(cfg.mode.as_str(), "all" | "runs" | "batches") {
                    anyhow::bail!("--mode must be all, runs or batches");
                }
                i += 2;
            }
            "--timeout-ms" => {
                let ms: u64 = need(i)?.parse().context("--timeout-ms must be an integer")?;
                cfg.timeout = Duration::from_millis(ms.max(1));
                i += 2;
            }
            "--poll-ms" => {
                let ms: u64 = need(i)?.parse().context("--poll-ms must be an integer")?;
                cfg.poll = Duration::from_millis(ms.max(1));
                i += 2;
            }
            "--port-base" => {
                cfg.port_base = need(i)?.parse().context("--port-base must be a port")?;
                i += 2;
            }
            "--json" => {
                cfg.json_out = Some(need(i)?.to_string());
                i += 2;
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument: {other} (--help)"),
        }
    }
    Ok(cfg)
}

fn resolve_engine(cfg: &Config) -> Result<String> {
    match cfg.engine.as_deref() {
        Some(path) => {
            let meta = std::fs::metadata(path)
                .with_context(|| format!("--engine {path} does not exist"))?;
            let res = engine_resolve::EngineResolution {
                path: path.to_string(),
                source: engine_resolve::EngineSource::EnvPin,
                mtime: meta.modified().ok(),
                size_bytes: Some(meta.len()),
                newest_source_mtime: None,
            };
            engine_resolve::announce(&res, "acceptance");
            Ok(res.path)
        }
        None => {
            let res = engine_resolve::resolve_engine_binary(
                engine_resolve::engine_env_pin().as_deref(),
                &engine_resolve::engine_candidate_paths(),
                Some(std::path::Path::new(engine_resolve::ENGINE_SOURCE_ROOT)),
                false,
            )?;
            engine_resolve::announce(&res, "acceptance");
            Ok(res.path)
        }
    }
}

/// Find the next free localhost port at or after `base`, without touching
/// any port held by another wave.
fn next_port(base: u16, next: &mut u16) -> Result<u16> {
    for _ in 0..500 {
        let p = *next;
        *next = next.saturating_add(1);
        if std::net::TcpListener::bind(("127.0.0.1", p)).is_ok() {
            return Ok(p);
        }
    }
    anyhow::bail!("no free CDP port at or after {base}")
}

#[derive(Debug, Clone, Serialize)]
struct RunSample {
    target: String,
    site: String,
    url: String,
    run: usize,
    boot_ms: f64,
    setup_ms: f64,
    nav_ms: f64,
    dcl_ms: f64,
    load_ms: f64,
    tte_ms: f64,
    found: bool,
    /// KYVELIX-W711A: throttle/challenge/captcha/consent page (excluded from
    /// readiness, reported separately in the JSON).
    blocked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    block_reason: Option<String>,
    checks: u32,
    structured: Option<Structured>,
    rss_kb: u64,
    pss_kb: u64,
    cpu_ms: f64,
    cpu_pct: f64,
    jobs_per_sec: f64,
    processes: usize,
}

#[derive(Debug, Clone, Serialize)]
struct TabDetail {
    index: usize,
    site: String,
    found: bool,
    /// KYVELIX-W711A: block/interstitial tab (reported separately).
    blocked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    block_reason: Option<String>,
    tte_ms: f64,
    checks: u32,
    structured: Option<Structured>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct BatchSample {
    target: String,
    tabs: usize,
    boot_ms: f64,
    wall_ms: f64,
    per_tab_tte_med_ms: f64,
    per_tab_tte_p95_ms: f64,
    per_tab_tte_min_ms: f64,
    per_tab_tte_max_ms: f64,
    found: usize,
    /// KYVELIX-W711A: tabs whose page was a block/interstitial.
    blocked: usize,
    errors: usize,
    jobs_per_sec: f64,
    rss_kb: u64,
    pss_kb: u64,
    cpu_ms: f64,
    cpu_pct: f64,
    processes: usize,
    detail: Vec<TabDetail>,
}

async fn one_run(
    cfg: &Config,
    engine: &str,
    target: Target,
    site: &testkit::acceptance::Site,
    run: usize,
    port: u16,
) -> Result<RunSample> {
    let tag = format!("{}-{}-{}", target.key(), site.key, run);
    let t_spawn = Instant::now();
    let mut browser = spawn_target(target, engine, &cfg.chrome, port, &tag)?;
    let boot_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;
    let pid = browser.pid();
    let ws_url = browser.ws_url().to_string();

    let result = async {
        let mut cdp = CdpClient::connect(&ws_url)
            .await
            .context("connecting to CDP WebSocket")?;
        for m in ["Runtime.enable", "Page.enable", "Log.enable"] {
            let _ = cdp.call(m, json!({}), None).await;
        }
        let t_setup = Instant::now();
        let session = open_tab(&mut cdp).await?;
        let setup_ms = t_setup.elapsed().as_secs_f64() * 1000.0;

        let cpu_start = read_tree_cpu_ms(pid);
        let (data, tte_ms, nav_ms, dcl_ms, load_ms, checks) =
            navigate_and_extract(&mut cdp, &session, site.url, cfg.timeout, cfg.poll).await?;
        let cpu_ms = (read_tree_cpu_ms(pid) - cpu_start).max(0.0);
        let mem = read_tree_mem(pid);
        let found = data.as_ref().map(|s| s.ready()).unwrap_or(false);
        let block_reason = data.as_ref().and_then(|s| s.block_reason());
        let blocked = block_reason.is_some();
        Ok::<RunSample, anyhow::Error>(RunSample {
            target: target.key().to_string(),
            site: site.name.to_string(),
            url: site.url.to_string(),
            run,
            boot_ms,
            setup_ms,
            nav_ms,
            dcl_ms,
            load_ms,
            tte_ms,
            found,
            blocked,
            block_reason,
            checks,
            structured: data,
            rss_kb: mem.rss_kb,
            pss_kb: mem.pss_kb,
            cpu_ms,
            cpu_pct: cpu_pct(cpu_ms, tte_ms),
            jobs_per_sec: jobs_per_sec_one(tte_ms),
            processes: mem.processes,
        })
    }
    .await;

    browser.kill();
    result
}

async fn one_batch(
    cfg: &Config,
    engine: &str,
    target: Target,
    tabs: usize,
    port: u16,
    sites: &[testkit::acceptance::Site],
) -> Result<BatchSample> {
    let tag = format!("{}-batch{}", target.key(), tabs);
    let t_spawn = Instant::now();
    let mut browser = spawn_target(target, engine, &cfg.chrome, port, &tag)?;
    let boot_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;
    let pid = browser.pid();
    let ws_url = browser.ws_url().to_string();

    let result = async {
        let (out, acct) = run_tab_batch(&ws_url, pid, tabs, sites, cfg.timeout, cfg.poll).await?;
        let mut tt = Vec::new();
        let mut detail = Vec::with_capacity(out.len());
        let mut found = 0usize;
        let mut blocked = 0usize;
        let mut errors = 0usize;
        for tab in out {
            let ok = tab.data.as_ref().map(|s| s.ready()).unwrap_or(false);
            let reason = tab.data.as_ref().and_then(|s| s.block_reason());
            if reason.is_some() {
                blocked += 1;
            }
            if ok {
                found += 1;
            }
            if tab.error.is_some() {
                errors += 1;
            }
            tt.push(tab.tte_ms);
            detail.push(TabDetail {
                index: tab.index,
                site: tab.site,
                found: ok,
                blocked: reason.is_some(),
                block_reason: reason,
                tte_ms: tab.tte_ms,
                checks: tab.checks,
                structured: tab.data,
                error: tab.error,
            });
        }
        Ok::<BatchSample, anyhow::Error>(BatchSample {
            target: target.key().to_string(),
            tabs,
            boot_ms,
            wall_ms: acct.wall_ms,
            per_tab_tte_med_ms: percentile_f64(&tt, 50.0),
            per_tab_tte_p95_ms: percentile_f64(&tt, 95.0),
            per_tab_tte_min_ms: tt.iter().cloned().fold(f64::INFINITY, f64::min),
            per_tab_tte_max_ms: tt.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
            found,
            blocked,
            errors,
            jobs_per_sec: jobs_per_sec_batch(tabs, acct.wall_ms),
            rss_kb: acct.rss_kb,
            pss_kb: acct.pss_kb,
            cpu_ms: acct.cpu_ms,
            cpu_pct: cpu_pct(acct.cpu_ms, acct.wall_ms),
            processes: acct.processes,
            detail,
        })
    }
    .await;

    browser.kill();
    result
}

/// Compare the first successful structured extraction per (target, site).
fn build_parity(runs: &[RunSample]) -> Vec<Value> {
    let mut by: BTreeMap<(String, String), Structured> = BTreeMap::new();
    for r in runs {
        if let Some(s) = &r.structured {
            if s.ready() {
                by.entry((r.target.clone(), r.site.clone()))
                    .or_insert_with(|| s.clone());
            }
        }
    }
    let mut rows = Vec::new();
    for site in SITES {
        let get = |t: &str| by.get(&(t.to_string(), site.name.to_string()));
        let jsc = get("jsc");
        let qjs = get("quickjs");
        let chrome = get("chrome");
        let cmp = |f: &dyn Fn(&Structured) -> bool| -> Option<bool> {
            match (jsc, qjs, chrome) {
                (Some(a), Some(b), Some(c)) => Some(f(a) && f(b) && f(c)),
                _ => None,
            }
        };
        let title_match = cmp(&|s| s.title == jsc.unwrap().title);
        let links_match = cmp(&|s| s.links == jsc.unwrap().links);
        let text_sha_match = cmp(&|s| s.text_sha == jsc.unwrap().text_sha);
        let text_len_match = cmp(&|s| s.text_len == jsc.unwrap().text_len);
        let raw_len_match = cmp(&|s| s.raw_len == jsc.unwrap().raw_len);
        let all = match (
            title_match,
            links_match,
            text_sha_match,
            text_len_match,
            raw_len_match,
        ) {
            (Some(a), Some(b), Some(c), Some(d), Some(e)) => Some(a && b && c && d && e),
            _ => None,
        };
        rows.push(json!({
            "site": site.name,
            "jsc": jsc,
            "quickjs": qjs,
            "chrome": chrome,
            "title_match": title_match,
            "links_match": links_match,
            "text_sha_match": text_sha_match,
            "text_len_match": text_len_match,
            "raw_len_match": raw_len_match,
            "all_match": all,
        }));
    }
    rows
}

async fn run(cfg: Config) -> Result<()> {
    let engine = resolve_engine(&cfg)?;
    if cfg.targets.contains(&Target::Chrome) && !std::path::Path::new(&cfg.chrome).exists() {
        anyhow::bail!("--chrome {} does not exist", cfg.chrome);
    }
    println!(
        "[acceptance] KYVELIX-W384A | engine {} | chrome {} | targets {:?} | sites {} | runs {} | mode {}",
        engine,
        cfg.chrome,
        cfg.targets.iter().map(|t| t.key()).collect::<Vec<_>>(),
        cfg.sites.len(),
        cfg.runs,
        cfg.mode
    );
    let mut port = cfg.port_base;
    let mut runs: Vec<RunSample> = Vec::new();
    let mut parity_runs: Vec<RunSample> = Vec::new();
    let mut batches: Vec<BatchSample> = Vec::new();

    if cfg.mode == "all" || cfg.mode == "runs" {
        for target in &cfg.targets {
            for site in &cfg.sites {
                for i in 1..=cfg.runs {
                    let p = next_port(cfg.port_base, &mut port)?;
                    match one_run(&cfg, &engine, *target, site, i, p).await {
                        Ok(s) => {
                            println!(
                                "[acceptance] {:>7} {:<20} run {}/{} | TTE {:>8.1} ms | found {} | blk {} | links {} | sha {} | len {} | RSS {:.1} MB PSS {:.1} MB | CPU {:.1} ms ({:.1}%) | {:.2} jobs/s",
                                s.target,
                                s.site,
                                i,
                                cfg.runs,
                                s.tte_ms,
                                s.found,
                                s.block_reason.as_deref().unwrap_or("-"),
                                s.structured.as_ref().map(|x| x.links).unwrap_or(-1),
                                s.structured.as_ref().map(|x| x.text_sha.as_str()).unwrap_or("-"),
                                s.structured.as_ref().map(|x| x.text_len).unwrap_or(-1),
                                s.rss_kb as f64 / 1024.0,
                                s.pss_kb as f64 / 1024.0,
                                s.cpu_ms,
                                s.cpu_pct,
                                s.jobs_per_sec,
                            );
                            runs.push(s);
                        }
                        Err(e) => {
                            eprintln!(
                                "[acceptance] {} {} run {}/{} FAILED: {:#}",
                                target.key(),
                                site.name,
                                i,
                                cfg.runs,
                                e
                            );
                        }
                    }
                }
            }
        }
    }

    if cfg.mode == "all" || cfg.mode == "batches" {
        for target in &cfg.targets {
            for &tabs in &cfg.tabs {
                let p = next_port(cfg.port_base, &mut port)?;
                match one_batch(&cfg, &engine, *target, tabs, p, &cfg.batch_sites).await {
                    Ok(b) => {
                        println!(
                            "[acceptance] {:>7} tabs {:>2} | wall {:>8.1} ms | tab TTE med {:.1} p95 {:.1} | found {}/{} blocked {} err {} | RSS {:.1} MB PSS {:.1} MB | CPU {:.1} ms ({:.1}%) | {:.2} jobs/s",
                            b.target,
                            b.tabs,
                            b.wall_ms,
                            b.per_tab_tte_med_ms,
                            b.per_tab_tte_p95_ms,
                            b.found,
                            b.tabs,
                            b.blocked,
                            b.errors,
                            b.rss_kb as f64 / 1024.0,
                            b.pss_kb as f64 / 1024.0,
                            b.cpu_ms,
                            b.cpu_pct,
                            b.jobs_per_sec,
                        );
                        batches.push(b);
                    }
                    Err(e) => {
                        eprintln!(
                            "[acceptance] {} batch {} tabs FAILED: {:#}",
                            target.key(),
                            tabs,
                            e
                        );
                    }
                }
            }
        }
    }

    // Concurrent parity pass: all targets navigate the same live URL at
    // roughly the same instant, so rotating/dynamic front-page content is
    // shared instead of compared across minutes. (Chrome still boots ~0.4 s
    // later than the engine; HN is stable across that gap, Wikipedia's
    // donation-banner JS is not — the report calls that out.)
    if cfg.mode == "all" {
        for site in &cfg.sites {
            let mut jobs = Vec::new();
            for target in &cfg.targets {
                let p = next_port(cfg.port_base, &mut port)?;
                jobs.push((*target, p));
            }
            let futs = jobs
                .iter()
                .map(|(target, p)| one_run(&cfg, &engine, *target, site, 0, *p));
            let results = join_all(futs).await;
            for (i, res) in results.into_iter().enumerate() {
                match res {
                    Ok(s) => {
                        println!(
                            "[parity] {:>7} {:<20} | TTE {:>8.1} ms | title {:?} | links {} | sha {} | len {}",
                            s.target,
                            s.site,
                            s.tte_ms,
                            s.structured.as_ref().map(|x| x.title.as_str()).unwrap_or("-"),
                            s.structured.as_ref().map(|x| x.links).unwrap_or(-1),
                            s.structured.as_ref().map(|x| x.text_sha.as_str()).unwrap_or("-"),
                            s.structured.as_ref().map(|x| x.text_len).unwrap_or(-1),
                        );
                        parity_runs.push(s);
                    }
                    Err(e) => {
                        let target = jobs
                            .get(i)
                            .map(|(t, _)| t.key())
                            .unwrap_or("?");
                        eprintln!("[parity] {} {} FAILED: {:#}", target, site.name, e);
                    }
                }
            }
        }
    }

    let parity_source: &[RunSample] = if parity_runs.is_empty() {
        &runs
    } else {
        &parity_runs
    };
    let parity = build_parity(parity_source);
    let doc = json!({
        "wave": "KYVELIX-W384A",
        "engine": engine,
        "chrome": cfg.chrome,
        "runs": runs,
        "parity_runs": parity_runs,
        "parity": parity,
        "batches": batches,
    });
    if let Some(path) = &cfg.json_out {
        std::fs::write(path, serde_json::to_string_pretty(&doc)?)
            .with_context(|| format!("writing JSON to {path}"))?;
        println!("[acceptance] json: {path}");
    }
    // KYVELIX-W711A: a block/interstitial run is excluded, not failed — the
    // site refused to serve content, which is not an engine defect. It is
    // still never counted as an extraction (see `Structured::ready`).
    let all_found = runs.iter().all(|r| r.found || r.blocked)
        && parity_runs.iter().all(|r| r.found || r.blocked)
        && batches.iter().all(|b| b.found + b.blocked == b.tabs);
    let blocked_total = runs.iter().filter(|r| r.blocked).count()
        + parity_runs.iter().filter(|r| r.blocked).count()
        + batches.iter().map(|b| b.blocked).sum::<usize>();
    println!(
        "[acceptance] {} single runs, {} parity runs, {} batches | blocked (excluded, not extracted) {} | verdict {}",
        runs.len(),
        parity_runs.len(),
        batches.len(),
        blocked_total,
        if all_found { "PASS" } else { "FAIL" }
    );
    Ok(())
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[acceptance] argument error: {e:#}\n{USAGE}");
            std::process::exit(2);
        }
    };
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[acceptance] failed to build tokio runtime: {e}");
            std::process::exit(2);
        }
    };
    match rt.block_on(run(cfg)) {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            eprintln!("[acceptance] ERROR: {e:#}");
            std::process::exit(2);
        }
    }
}