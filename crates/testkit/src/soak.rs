//! kyvelix-soak — 100-tab soak driver (M11 E5: 100 tabs ≤ 2.0 GB, §12).
//!
//! Spawns the engine, opens N tabs over ONE CDP connection
//! (`Target.createTarget` → `Target.attachToTarget` (flatten) → session
//! `Page.navigate`), navigates a mixed corpus (one `about:blank`, inline
//! `data:` pages, and vendored WPT fixtures served by the embedded fixture
//! server), and samples engine memory after every tab:
//!
//! * **total RSS** — `/proc/<pid>/smaps_rollup` (`Rss:`), falling back to
//!   `VmRSS` in `/proc/<pid>/status`, plus the kernel `VmHWM` high-water mark;
//! * **per-tab footprint** — CDP `Memory.getDOMCounters` on the tab's
//!   session (the engine is ONE process, so a per-tab RSS number does not
//!   exist to sample: the per-tab cost is the marginal RSS delta, and the DOM
//!   counters are the engine-visible per-tab attribution).
//!
//! Prints a per-tab table and asserts the high-water total against the §12
//! budget (default 2.0 GiB). Exits 0 on PASS, 1 on a budget/tab failure, 2 on
//! a setup error.
//!
//! Usage (from the workspace root, after `make build`):
//!   kyvelix-soak [--tabs 100] [--nav-rounds 1] [--port 9555]
//!                [--fixture-port 9556] [--wpt-root third_party/wpt]
//!                [--budget-gb 2.0] [--nav-timeout-ms 20000]
//!                [--sample-every 10] [--no-server]
//!                [--js-backend jsc]
//!
//! The engine is always spawned with `--js-backend jsc` (JSC is the default
//! backend on a `backend-jsc` build); pass `--js-backend quickjs` to override
//! for comparison only — QuickJS is kept as the jsrt fallback and is NOT used
//! for measurements.
//!
//! Env: WPT_ENGINE_BIN (engine pin), WPT_ENGINE_VLIMIT_KB (address-space cap,
//! 0 disables), KYVELIX_SOAK_CDP_PORT / KYVELIX_SOAK_FIXTURE_PORT (port
//! defaults), WPT_ENGINE_LOG (engine stderr tee file).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::json;
use testkit::engine_resolve;
use testkit::harness::{
    attribute_deltas, default_corpus, evaluate_soak, read_rss_sample, render_tab_table,
    spawn_engine, CdpClient, CorpusKind, RssSample, TabRow, DEFAULT_SOAK_CDP_PORT,
    DEFAULT_SOAK_FIXTURE_PORT,
};
use testkit::wpt_server::WptServer;

/// Per-navigation budget: a page that has not reached
/// domContentEventFired by then is recorded as a navigation timeout (the soak
/// keeps going — one wedged page must not abort the fleet measurement).
const DEFAULT_NAV_TIMEOUT_MS: u64 = 20_000;

#[derive(Debug, Clone)]
struct SoakConfig {
    tabs: usize,
    nav_rounds: usize,
    cdp_port: u16,
    fixture_port: u16,
    wpt_root: PathBuf,
    use_server: bool,
    budget_gb: f64,
    nav_timeout: Duration,
    sample_every: usize,
    /// JS backend the engine is spawned with. Defaults to `"jsc"` (JSC is the
    /// measurement backend; QuickJS stays the jsrt fallback, not measured).
    js_backend: Option<String>,
}

impl Default for SoakConfig {
    fn default() -> Self {
        let env_port = |var: &str, dflt: u16| {
            std::env::var(var)
                .ok()
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(dflt)
        };
        Self {
            tabs: 100,
            nav_rounds: 1,
            cdp_port: env_port("KYVELIX_SOAK_CDP_PORT", DEFAULT_SOAK_CDP_PORT),
            fixture_port: env_port("KYVELIX_SOAK_FIXTURE_PORT", DEFAULT_SOAK_FIXTURE_PORT),
            // KYVELIX-WKA105: root-derived (binary ascent / build tree), never CWD-derived.
            wpt_root: testkit::wpt_paths::derive_wpt_root_lossy(),
            use_server: true,
            budget_gb: 2.0,
            nav_timeout: Duration::from_millis(DEFAULT_NAV_TIMEOUT_MS),
            sample_every: 10,
            js_backend: Some("jsc".to_string()),
        }
    }
}

fn parse_args() -> Result<SoakConfig> {
    let mut cfg = SoakConfig::default();
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--tabs" => {
                i += 1;
                cfg.tabs = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .context("--tabs needs a positive integer")?;
            }
            "--nav-rounds" => {
                i += 1;
                cfg.nav_rounds = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .context("--nav-rounds needs a positive integer")?;
            }
            "--port" => {
                i += 1;
                cfg.cdp_port = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .context("--port needs a port number")?;
            }
            "--fixture-port" => {
                i += 1;
                cfg.fixture_port = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .context("--fixture-port needs a port number")?;
            }
            "--wpt-root" => {
                i += 1;
                cfg.wpt_root = PathBuf::from(
                    args.get(i)
                        .context("--wpt-root needs a path")?
                        .as_str(),
                );
            }
            "--budget-gb" => {
                i += 1;
                cfg.budget_gb = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .context("--budget-gb needs a number")?;
            }
            "--nav-timeout-ms" => {
                i += 1;
                let ms: u64 = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .context("--nav-timeout-ms needs milliseconds")?;
                cfg.nav_timeout = Duration::from_millis(ms);
            }
            "--sample-every" => {
                i += 1;
                cfg.sample_every = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .context("--sample-every needs a positive integer")?;
            }
            "--js-backend" => {
                i += 1;
                let v = args
                    .get(i)
                    .context("--js-backend needs a backend name (e.g. jsc)")?
                    .to_string();
                // Empty string = spawn the engine with no --js-backend flag so
                // the engine's default selector (incl. extraction mode) applies.
                cfg.js_backend = if v.is_empty() { None } else { Some(v) };
            }
            "--no-server" => cfg.use_server = false,
            "--help" | "-h" => {
                println!("{}", USAGE);
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument: {} ({})", other, USAGE),
        }
        i += 1;
    }
    if cfg.tabs == 0 {
        anyhow::bail!("--tabs must be at least 1");
    }
    if cfg.nav_rounds == 0 {
        anyhow::bail!("--nav-rounds must be at least 1");
    }
    if cfg.sample_every == 0 {
        cfg.sample_every = 1;
    }
    Ok(cfg)
}

const USAGE: &str = "\
kyvelix-soak — 100-tab soak driver (M11 E5: 100 tabs <= 2.0 GB, spec §12)

  --tabs N             tabs to open (default 100)
  --nav-rounds N       navigate every tab N times (default 1)
  --port P             engine CDP port (default 9555, env KYVELIX_SOAK_CDP_PORT)
  --fixture-port P     local WPT fixture server port (default 9556)
  --wpt-root PATH      vendored WPT corpus root (default third_party/wpt)
  --no-server          skip the fixture server (data: corpus only)
  --budget-gb X        total RSS high-water budget in GiB (default 2.0)
  --js-backend KIND    engine --js-backend (default jsc; empty string = engine default)
  --nav-timeout-ms MS  per-navigation budget (default 20000)
  --sample-every N     progress line every N tabs (default 10)";

/// Fail fast when a stale engine still holds the CDP port.
///
/// KYVELIX-WKA62: delegates to the shared port guard — reuse-aware probe
/// (`TIME_WAIT` no longer trips it), bounded wait for a previous engine that
/// is still dying, and a holder-naming error for a live foreign engine.
fn ensure_port_free(port: u16) -> Result<()> {
    testkit::port_guard::ensure_listenable_blocking(port, "kyvelix-soak")
        .map_err(|e| anyhow::anyhow!(e))
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[soak] argument error: {}\n{}", e, USAGE);
            std::process::exit(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[soak] failed to build the tokio runtime: {}", e);
            std::process::exit(2);
        }
    };
    match runtime.block_on(run_soak(cfg)) {
        Ok(verdict) => {
            println!();
            if verdict.pass {
                println!("SOAK: PASS");
                std::process::exit(0);
            } else {
                for reason in &verdict.reasons {
                    println!("SOAK FAIL: {}", reason);
                }
                println!("SOAK: FAIL");
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("[soak] ERROR: {:#}", e);
            std::process::exit(2);
        }
    }
}

async fn run_soak(cfg: SoakConfig) -> Result<testkit::harness::SoakVerdict> {
    // ---- engine resolution (shared provenance + staleness signals) --------
    let engine = engine_resolve::resolve_engine_binary(
        engine_resolve::engine_env_pin().as_deref(),
        &engine_resolve::engine_candidate_paths(),
        Some(Path::new(engine_resolve::ENGINE_SOURCE_ROOT)),
        false,
    )?;
    engine_resolve::announce(&engine, "soak");
    let binary = engine.path.clone();

    ensure_port_free(cfg.cdp_port)?;

    // ---- fixture server (vendored WPT corpus) ------------------------------
    let server = if cfg.use_server {
        if cfg.wpt_root.exists() {
            let s = WptServer::start_on_port(cfg.wpt_root.clone(), cfg.fixture_port)
                .await
                .context("starting the WPT fixture server")?;
            println!(
                "[soak] fixture server: http://127.0.0.1:{} (root {})",
                s.port(),
                cfg.wpt_root.display()
            );
            Some(s)
        } else {
            eprintln!(
                "[soak] WARNING: wpt root {} does not exist — running the data: corpus only",
                cfg.wpt_root.display()
            );
            None
        }
    } else {
        None
    };
    let fixture_port = server.as_ref().map(|s| s.port());
    let corpus = default_corpus(fixture_port);
    let fixture_entries = corpus
        .iter()
        .filter(|c| c.kind == CorpusKind::Fixture)
        .count();
    println!(
        "[soak] corpus: {} entries ({} fixture, {} data, 1 blank)",
        corpus.len(),
        fixture_entries,
        corpus.len() - fixture_entries - 1
    );

    // ---- engine -------------------------------------------------------------
    let engine_args: Vec<&str> = match cfg.js_backend.as_deref() {
        Some(kind) => vec!["--js-backend", kind],
        None => Vec::new(),
    };
    let mut engine_proc = spawn_engine(&binary, cfg.cdp_port, &engine_args)?;
    println!(
        "[soak] engine pid {} ready: {}",
        engine_proc.pid, engine_proc.ws_url
    );
    let pid = engine_proc.pid;

    let ws_url = engine_proc.ws_url.clone();
    let result = soak_tabs(&cfg, &corpus, pid, &ws_url).await;

    // Sample BEFORE the kill: /proc/<pid> disappears with the process, and a
    // post-mortem read would report a meaningless 0 MB.
    let final_sample = read_rss_sample(pid).unwrap_or(RssSample {
        rss_kb: 0,
        hwm_kb: 0,
    });

    // ---- teardown (always) ---------------------------------------------------
    engine_proc.kill();
    if let Some(s) = server {
        s.stop();
    }

    let (mut rows, baseline, wall) = result?;

    // ---- report ----------------------------------------------------------------
    attribute_deltas(&mut rows, baseline.rss_kb);
    println!();
    println!("===== SOAK PER-TAB TABLE =====");
    print!("{}", render_tab_table(&rows));
    println!();
    println!("===== SOAK RESULT =====");
    println!("tabs:            {}", rows.len());
    println!(
        "navigations:     {} ({} round(s) x {} tab(s))",
        cfg.nav_rounds * rows.len(),
        cfg.nav_rounds,
        rows.len()
    );
    println!("duration:        {:.1} s", wall.as_secs_f64());
    println!(
        "baseline RSS:    {:.1} MB (pid {}, 0 tabs)",
        baseline.rss_mb(),
        pid
    );
    println!(
        "final RSS:       {:.1} MB (VmHWM {:.1} MB)",
        final_sample.rss_mb(),
        final_sample.hwm_mb()
    );
    let marginal: u64 = rows.iter().map(|r| r.delta_kb).sum();
    println!(
        "marginal total:  {:.1} MB over {} tabs ({:.0} kB/tab avg)",
        marginal as f64 / 1024.0,
        rows.len(),
        marginal as f64 / rows.len().max(1) as f64
    );
    println!(
        "note: the engine is ONE process — per-tab numbers are marginal RSS \
         attributions plus CDP Memory.getDOMCounters, not isolated per-tab RSS."
    );

    let verdict = evaluate_soak(&rows, cfg.tabs, cfg.budget_gb, final_sample.hwm_kb);
    println!(
        "high-water:      {:.1} MB (budget {:.1} MB)",
        verdict.high_water_mb(),
        verdict.budget_mb()
    );
    Ok(verdict)
}

/// Open `cfg.tabs` tabs, navigate each through the corpus round-robin, sample
/// memory after every tab, then run the extra navigation rounds. Returns the
/// per-tab rows, the baseline sample, and the total wall time.
async fn soak_tabs(
    cfg: &SoakConfig,
    corpus: &[testkit::harness::CorpusEntry],
    pid: u32,
    ws_url: &str,
) -> Result<(Vec<TabRow>, RssSample, Duration)> {
    let started = Instant::now();
    let mut cdp = CdpClient::connect(ws_url)
        .await
        .context("connecting to the engine CDP WebSocket")?;

    // Browser-level domains (same set the WPT runner enables).
    for method in ["Runtime.enable", "Page.enable", "Log.enable"] {
        cdp.call(method, json!({}), None).await?;
    }

    let baseline = read_rss_sample(pid).unwrap_or_default();
    println!(
        "[soak] baseline: RSS {:.1} MB, VmHWM {:.1} MB (pid {})",
        baseline.rss_mb(),
        baseline.hwm_mb(),
        pid
    );

    let mut rows: Vec<TabRow> = Vec::with_capacity(cfg.tabs);
    let mut open: Vec<(String, String)> = Vec::with_capacity(cfg.tabs); // (targetId, sessionId)
    let mut nav_failures = 0usize;

    for idx in 1..=cfg.tabs {
        let entry = &corpus[(idx - 1) % corpus.len()];
        let target: String = cdp
            .call(
                "Target.createTarget",
                json!({ "url": "about:blank" }),
                None,
            )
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
        cdp.call("Runtime.enable", json!({}), Some(&session))
            .await?;

        let nav_start = Instant::now();
        let nav_timed_out = match navigate_and_wait(
            &mut cdp,
            &session,
            &entry.url,
            cfg.nav_timeout,
        )
        .await
        {
            Ok(()) => false,
            Err(_) => {
                nav_failures += 1;
                true
            }
        };
        let nav_ms = nav_start.elapsed().as_millis() as u64;

        // Per-tab engine-visible footprint (the engine hosts every tab in one
        // process, so this is the attribution CDP can give us). The engine
        // nests the counters under a `counters` key.
        let nodes = cdp
            .call("Memory.getDOMCounters", json!({}), Some(&session))
            .await
            .ok()
            .and_then(|v| {
                v.get("counters")
                    .and_then(|c| c.get("nodes"))
                    .and_then(|n| n.as_u64())
            })
            .unwrap_or(0);

        let sample = read_rss_sample(pid).unwrap_or_default();
        rows.push(TabRow {
            idx,
            target: target.chars().take(12).collect(),
            kind: entry.kind,
            url: entry.url.clone(),
            rss_kb: sample.rss_kb,
            delta_kb: 0,
            nodes,
            nav_ms,
            nav_timeout: nav_timed_out,
        });
        open.push((target, session));

        if idx % cfg.sample_every == 0 || idx == cfg.tabs {
            println!(
                "[soak] {:>3}/{} tabs open — RSS {:.1} MB (VmHWM {:.1} MB), nav failures {}",
                idx,
                cfg.tabs,
                sample.rss_mb(),
                sample.hwm_kb as f64 / 1024.0,
                nav_failures
            );
        }
    }

    // Extra navigation rounds: re-navigate every open tab round-robin. The
    // per-tab table stays the open-phase snapshot; rounds only add pressure
    // and fresh RSS samples (the last one feeds the high-water mark).
    for round in 2..=cfg.nav_rounds {
        for (tab, (_target, session)) in open.iter().enumerate() {
            let entry = &corpus[(round - 1 + tab) % corpus.len()];
            if navigate_and_wait(&mut cdp, session, &entry.url, cfg.nav_timeout)
                .await
                .is_err()
            {
                nav_failures += 1;
                if let Some(row) = rows.get_mut(tab) {
                    row.nav_timeout = true;
                }
            }
        }
        let sample = read_rss_sample(pid).unwrap_or_default();
        println!(
            "[soak] round {}/{} done — RSS {:.1} MB (VmHWM {:.1} MB), nav failures {}",
            round,
            cfg.nav_rounds,
            sample.rss_mb(),
            sample.hwm_kb as f64 / 1024.0,
            nav_failures
        );
    }

    Ok((rows, baseline, started.elapsed()))
}

/// Navigate a session and wait for `Page.domContentEventFired`.
async fn navigate_and_wait(
    cdp: &mut CdpClient,
    session: &str,
    url: &str,
    budget: Duration,
) -> Result<()> {
    let response = cdp
        .call("Page.navigate", json!({ "url": url }), Some(session))
        .await?;
    if let Some(err) = response.get("errorText") {
        anyhow::bail!("Page.navigate error: {}", err);
    }
    cdp.wait_for_event("Page.domContentEventFired", budget)
        .await?;
    Ok(())
}