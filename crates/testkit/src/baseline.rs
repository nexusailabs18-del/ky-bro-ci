//! kyvelix-baseline — KYVELIX vs native Chrome under an identical page and
//! network, measured WITHOUT the benchmark harness on the critical path
//! (KYVELIX-W342A).
//!
//! Two problems this binary exists to solve:
//!
//! 1. **Readiness has to be measured without the rig.** `kyvelix-phases`
//!    answers "how long did the page take?" with a number that contains a
//!    fixed 100 ms settle window, a DOM paint poll over `Runtime.evaluate`,
//!    and the harness's own `Instant` as the clock. Here the critical path is
//!    `Page.navigate` -> stop reading the instant `Page.loadEventFired`
//!    arrives: no settle, no poll, and the readiness deltas are the
//!    differences between the CDP events' OWN `timestamp` fields, so the
//!    harness clock never enters them. `Performance.getMetrics` supplies the
//!    CPU side (see [`readiness`]).
//!
//! 2. **A comparison needs the same page and the same network for both
//!    targets.** Both are driven through the identical CDP sequence on the
//!    same live URL, alternating runs so a network hiccup lands on one target
//!    and its next run rather than systematically on one of them, and the
//!    report takes the median of N runs per target.
//!
//! Native Chrome is launched from
//! `/mnt/temp/chrome-for-testing/chrome-linux64/chrome` (the same
//! Chrome-for-Testing 131 build the CDP contract tests are pinned to) with a
//! throwaway profile, so it starts cold exactly like the engine.
//!
//! Usage (from the workspace root):
//!   kyvelix-baseline [--url https://news.ycombinator.com] [--runs 3]
//!                   [--engine-port 9575] [--chrome-port 9576]
//!                   [--engine /path/to/kyvelix]
//!                   [--chrome /mnt/temp/chrome-for-testing/chrome-linux64/chrome]
//!                   [--json baseline.json]
//!
//! Env: WPT_ENGINE_BIN (engine pin), KYVELIX_BASELINE_ENGINE_PORT,
//! KYVELIX_BASELINE_CHROME_PORT.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::json;

use testkit::engine_resolve;
use testkit::harness::{spawn_engine, CdpClient, RssSample};
use testkit::readiness::{
    collect_readiness, drain_paint_events, read_process_tree_rss_kb, sample_json,
    ChromeProcess, DocTimeline, ReadinessSample, TARGET_CHROME, TARGET_KYVELIX,
};

/// The navigate burst's quiet window: a BOUND, not a wait. The read stops the
/// instant `Page.loadEventFired` lands, so a fast page costs 0 ms; it must
/// simply exceed a live page's navigate RTT (HN's document fetch is ~1 s and
/// the engine answers `Page.navigate` only after the commit, so the W338A
/// default of 250 ms makes a live page look wedged).
const DEFAULT_QUIET: Duration = Duration::from_secs(30);

/// Chrome's paint drain: a bounded read for a `firstPaint` that lands after
/// `load`. It runs only after the readiness numbers are fixed.
const CHROME_PAINT_DRAIN: Duration = Duration::from_millis(500);

/// Default page: the same live HN page the W338A traffic wave measured.
const DEFAULT_URL: &str = "https://news.ycombinator.com/";

/// The Chrome-for-Testing build the CDP contract tests are pinned to.
const DEFAULT_CHROME: &str = "/mnt/temp/chrome-for-testing/chrome-linux64/chrome";

/// Engine CDP port (distinct from phases 9571, breakdown 9574, soak 9555).
const DEFAULT_ENGINE_PORT: u16 = 9575;

/// Chrome debugging port. Both engines use DIFFERENT ports so a run can be
/// repeated without waiting for a TIME_WAIT to clear.
const DEFAULT_CHROME_PORT: u16 = 9576;

struct Config {
    url: String,
    runs: usize,
    engine_port: u16,
    chrome_port: u16,
    engine: Option<String>,
    chrome: String,
    json_out: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        let env_port = |var: &str, dflt: u16| {
            std::env::var(var)
                .ok()
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(dflt)
        };
        Self {
            url: DEFAULT_URL.to_string(),
            runs: 3,
            engine_port: env_port("KYVELIX_BASELINE_ENGINE_PORT", DEFAULT_ENGINE_PORT),
            chrome_port: env_port("KYVELIX_BASELINE_CHROME_PORT", DEFAULT_CHROME_PORT),
            engine: None,
            chrome: DEFAULT_CHROME.to_string(),
            json_out: None,
        }
    }
}

const USAGE: &str = "\
  kyvelix-baseline — KYVELIX vs native Chrome, harness-independent readiness

   --url URL           page for BOTH targets (default news.ycombinator.com)
   --runs N            runs per target, alternating (median reported; default 3)
   --engine-port P     KYVELIX CDP port (default 9575)
   --chrome-port P     Chrome debugging port (default 9576)
   --engine PATH       explicit KYVELIX binary (else resolved like every runner)
   --chrome PATH       explicit Chrome binary (default: Chrome-for-Testing 131)
   --json PATH         write every sample as JSON
";

fn parse_args() -> Result<Config> {
    let mut cfg = Config::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--url" => cfg.url = args.next().context("--url needs a value")?,
            "--runs" => {
                let v = args.next().context("--runs needs a value")?;
                cfg.runs = v
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n >= 1)
                    .context("--runs must be a positive integer")?;
            }
            "--engine-port" => {
                cfg.engine_port = args
                    .next()
                    .context("--engine-port needs a value")?
                    .parse::<u16>()
                    .context("--engine-port is not a port")?
            }
            "--chrome-port" => {
                cfg.chrome_port = args
                    .next()
                    .context("--chrome-port needs a value")?
                    .parse::<u16>()
                    .context("--chrome-port is not a port")?
            }
            "--engine" => cfg.engine = Some(args.next().context("--engine needs a value")?),
            "--chrome" => cfg.chrome = args.next().context("--chrome needs a value")?,
            "--json" => cfg.json_out = Some(args.next().context("--json needs a value")?.into()),
            "-h" | "--help" => {
                println!("{}", USAGE);
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument {} — see --help", other),
        }
    }
    Ok(cfg)
}

fn resolve_engine(cfg: &Config) -> Result<String> {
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
    engine_resolve::announce(&resolution, "baseline");
    Ok(resolution.path.clone())
}

fn ensure_port_free(port: u16, what: &str) -> Result<()> {
    match std::net::TcpListener::bind(("127.0.0.1", port)) {
        Ok(_) => Ok(()),
        Err(_) => anyhow::bail!(
            "port {} is already bound — a stale {} is likely still running \
             (find the PID with `ss -ltnp | grep :{}` and kill it)",
            port,
            what,
            port
        ),
    }
}

// ===========================================================================
// One KYVELIX readiness measurement
// ===========================================================================

/// Drive one fresh KYVELIX engine through the readiness measurement.
///
/// The critical path is `Performance.getMetrics` -> `Page.navigate` -> stop
/// on `Page.loadEventFired`. The RSS is sampled immediately after the load
/// event, and the ONLY bounded wait that can follow is the paint drain (which
/// cannot change a number that is already recorded).
async fn measure_kyvelix(cfg: &Config, binary: &str) -> Result<ReadinessSample> {
    ensure_port_free(cfg.engine_port, "kyvelix engine")?;
    let t_spawn = Instant::now();
    let mut proc = spawn_engine(binary, cfg.engine_port, &[])?;
    let pid = proc.pid;
    let ws_url = proc.ws_url.clone();
    let boot_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;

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
        // The CDP Performance domain: the engine answers getMetrics with its
        // own script-load breakdown, and enable turns the same accounting
        // into an event stream.
        cdp.call("Performance.enable", json!({}), Some(&session))
            .await?;

        let mut sample =
            collect_readiness(&mut cdp, &session, &cfg.url, TARGET_KYVELIX, DEFAULT_QUIET).await?;

        // First paint only, and only when the burst ended before it: the
        // bounded drain runs AFTER the readiness numbers are fixed.
        if sample.first_paint_ms <= 0.0 {
            if let Ok(extra) = drain_paint_events(&mut cdp, &session, CHROME_PAINT_DRAIN).await {
                if let Some(ev) = testkit::harness::find_burst_lifecycle_event(
                    &extra,
                    "firstPaint",
                    Some(&session),
                ) {
                    sample.first_paint_ms = ev.arrived_after_ms;
                    sample.missing.retain(|m| m != "Page.lifecycleEvent firstPaint");
                }
            }
        }
        // Whole-engine RSS at the load event: one process, so the single
        // /proc read IS the target's footprint.
        sample.rss_mb = read_rss_or_zero(pid).rss_mb();
        Ok::<ReadinessSample, anyhow::Error>(sample)
    }
    .await;
    proc.kill();
    let sample = result?;
    println!(
        "[baseline] kyvelix  engine pid {} boot {:.1} ms — doc DCL {:.1} / paint {:.1} / load {:.1} ms | RSS {:.1} MB",
        pid, boot_ms, sample.doc.dcl_ms, sample.doc.first_paint_ms, sample.doc.load_ms, sample.rss_mb
    );
    if !sample.missing.is_empty() {
        println!("[baseline] kyvelix  missing: {}", sample.missing.join(", "));
    }
    Ok(sample)
}

fn read_rss_or_zero(pid: u32) -> RssSample {
    testkit::harness::read_rss_sample(pid).unwrap_or(RssSample {
        rss_kb: 0,
        hwm_kb: 0,
    })
}

// ===========================================================================
// One Chrome readiness measurement
// ===========================================================================

/// Drive one fresh native Chrome through the SAME readiness measurement.
///
/// Chrome is the reference the engine is trying to match, so it gets exactly
/// the same CDP sequence, the same page, the same network and the same
/// "stop at `Page.loadEventFired`" rule. The one deliberate difference is
/// documented in the output: Chrome's footprint is its whole process tree
/// (browser + zygote + renderer), summed, because the engine is one process.
async fn measure_chrome(cfg: &Config) -> Result<ReadinessSample> {
    ensure_port_free(cfg.chrome_port, "chrome")?;
    // A throwaway profile dir in this wave's own namespace (never in the
    // repo): both targets start cold and on identical terms.
    let profile: PathBuf = std::env::temp_dir()
        .join("opencode")
        .join(format!("w342a-chrome-{}", std::process::id()));
    let mut proc = ChromeProcess::spawn(&cfg.chrome, cfg.chrome_port, &profile)?;
    let pid = proc.pid;
    let ws_url = proc.ws_url.clone();

    let result = async {
        let mut cdp = CdpClient::connect(&ws_url)
            .await
            .context("connecting to chrome's DevTools WebSocket")?;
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
        cdp.call("Performance.enable", json!({}), Some(&session)).await?;

        let mut sample =
            collect_readiness(&mut cdp, &session, &cfg.url, TARGET_CHROME, DEFAULT_QUIET).await?;
        // Chrome streams events continuously, so a first paint that lands
        // after `load` still shows up in a short follow-up read. Bounded, and
        // after the readiness numbers are fixed.
        if sample.first_paint_ms <= 0.0 {
            if let Ok(extra) = drain_paint_events(&mut cdp, &session, CHROME_PAINT_DRAIN).await {
                if let Some(ev) = testkit::harness::find_burst_lifecycle_event(
                    &extra,
                    "firstPaint",
                    Some(&session),
                ) {
                    sample.first_paint_ms = ev.arrived_after_ms;
                    sample.missing.retain(|m| m != "Page.lifecycleEvent firstPaint");
                }
            }
        }
        sample.rss_mb = read_process_tree_rss_kb(pid)
            .map(|s| s.rss_mb())
            .unwrap_or(0.0);
        // A document timeline is optional here too: Chrome's `init` lifecycle
        // event is usually present, but an about:blank target that was closed
        // early can leave it out without making the run invalid.
        if sample.doc.nav_start_ms <= 0.0 {
            sample.doc = DocTimeline::default();
            sample
                .missing
                .push("document timeline (no init/frameStartedLoading timestamp)".to_string());
        }
        Ok::<ReadinessSample, anyhow::Error>(sample)
    }
    .await;
    proc.kill();
    let sample = result?;
    println!(
        "[baseline] chrome  pid {} — doc DCL {:.1} / paint {:.1} / load {:.1} ms | RSS {:.1} MB",
        pid, sample.doc.dcl_ms, sample.doc.first_paint_ms, sample.doc.load_ms, sample.rss_mb
    );
    if !sample.missing.is_empty() {
        println!("[baseline] chrome  missing: {}", sample.missing.join(", "));
    }
    Ok(sample)
}

// ===========================================================================
// The alternating comparison
// ===========================================================================

async fn run(cfg: Config) -> Result<()> {
    let engine = resolve_engine(&cfg)?;
    if !std::path::Path::new(&cfg.chrome).exists() {
        anyhow::bail!("--chrome {} does not exist", cfg.chrome);
    }
    println!(
        "[baseline] KYVELIX-W342A — harness-independent readiness, {} run(s) per target, page {}",
        cfg.runs, cfg.url
    );
    println!(
        "[baseline] engine {} | chrome {} | critical path: Performance.getMetrics -> Page.navigate -> stop at Page.loadEventFired (no settle window, no DOM paint poll)",
        engine, cfg.chrome
    );
    println!(
        "[baseline] readiness = differences between the CDP events' own `timestamp` fields; harness arrival offsets are reported beside them, never added into them"
    );

    let mut kyvelix: Vec<ReadinessSample> = Vec::with_capacity(cfg.runs);
    let mut chrome: Vec<ReadinessSample> = Vec::with_capacity(cfg.runs);
    // Alternate the targets so a network hiccup is shared rather than
    // systematic: every target sees the same interleaved conditions.
    for i in 1..=cfg.runs {
        println!();
        println!("===== RUN {} / {} — KYVELIX =====", i, cfg.runs);
        kyvelix.push(measure_kyvelix(&cfg, &engine).await?);
        println!("===== RUN {} / {} — chrome =====", i, cfg.runs);
        chrome.push(measure_chrome(&cfg).await?);
    }

    println!();
    println!("===== READINESS — kyvelix (per run) =====");
    print!(
        "{}",
        testkit::readiness::render_readiness_table(&kyvelix)
    );
    println!();
    println!("===== READINESS — chrome (per run) =====");
    print!("{}", testkit::readiness::render_readiness_table(&chrome));
    println!();
    println!("===== PER-TARGET MEDIANS =====");
    print!(
        "{}",
        testkit::readiness::render_readiness_medians(&kyvelix.iter().chain(chrome.iter()).cloned().collect::<Vec<_>>())
    );
    println!();
    println!("===== KYVELIX vs CHROME (median of {} runs) =====", cfg.runs);
    print!(
        "{}",
        testkit::readiness::render_baseline_table(&kyvelix, &chrome)
    );
    println!();
    println!(
        "RSS note: kyvelix = one engine process (`/proc/<pid>/smaps_rollup`); chrome = the WHOLE process tree \
         (browser + zygote + renderer) summed from `/proc/<pid>/status VmRSS` — the same \"what did this page \
         cost the machine\" basis, not the same process model."
    );
    if let Some(path) = &cfg.json_out {
        let doc = json!({
            "wave": "KYVELIX-W342A",
            "kind": "kyvelix-chrome-readiness-baseline",
            "url": cfg.url,
            "runs_per_target": cfg.runs,
            "kyvelix": kyvelix.iter().map(sample_json).collect::<Vec<_>>(),
            "chrome": chrome.iter().map(sample_json).collect::<Vec<_>>(),
        });
        std::fs::write(path, serde_json::to_string_pretty(&doc)?)
            .with_context(|| format!("writing the JSON to {}", path.display()))?;
        println!("json:               {}", path.display());
    }

    let kyv_ok = kyvelix.iter().all(|s| s.missing.is_empty());
    let chr_ok = chrome.iter().all(|s| s.missing.is_empty());
    if !kyv_ok || !chr_ok {
        for reason in missing_reasons(&kyvelix, &chrome) {
            println!("BASELINE FAIL: {}", reason);
        }
        println!("BASELINE: FAIL");
        std::process::exit(1);
    }
    println!("BASELINE: PASS");
    Ok(())
}

/// The reasons a baseline run is not a clean comparison (a phase that never
/// arrived on either target).
fn missing_reasons(kyvelix: &[ReadinessSample], chrome: &[ReadinessSample]) -> Vec<String> {
    let mut out = Vec::new();
    for (label, samples) in [(TARGET_KYVELIX, kyvelix), (TARGET_CHROME, chrome)] {
        for (i, s) in samples.iter().enumerate() {
            if !s.missing.is_empty() {
                out.push(format!(
                    "{} run {} missing {}",
                    label,
                    i + 1,
                    s.missing.join(", ")
                ));
            }
        }
    }
    out
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[baseline] argument error: {}\n{}", e, USAGE);
            std::process::exit(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[baseline] failed to build the tokio runtime: {}", e);
            std::process::exit(2);
        }
    };
    match runtime.block_on(run(cfg)) {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            eprintln!("[baseline] ERROR: {:#}", e);
            std::process::exit(2);
        }
    }
}

/// Referenced so the `DocTimeline` import stays meaningful when a target
/// reports no document timeline at all.
#[allow(dead_code)]
const _DOC_TIMELINE_DEFAULT: fn() -> DocTimeline = DocTimeline::default;