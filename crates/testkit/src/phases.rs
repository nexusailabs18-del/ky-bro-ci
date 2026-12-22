//! kyvelix-phases — per-phase single-tab lifecycle timing (KYVELIX-W292A).
//!
//! Drives ONE tab through the engine over a browser-level flattened CDP
//! session and reports how long each lifecycle phase took, plus whole-engine
//! RSS at each phase:
//!
//!   boot → createTarget → attachToTarget → Page.navigate
//!       → Page.frameStartedLoading → Page.domContentEventFired
//!       → first non-empty paint → Page.loadEventFired
//!
//! The engine delivers CDP events only as the trailing burst of the command
//! that produced them (there is no background event push, and
//! `handle_with_events` clears events queued between commands), so the
//! navigation is issued through
//! [`CdpClient::call_collecting_events`], which keeps the id-matched
//! response AND the burst with per-event arrival offsets. Paint is observed
//! by polling `document.body.childNodes.length` over `Runtime.evaluate`
//! (`returnByValue`) until it is non-zero.
//!
//! The same binary run measures either JS backend: pass `--js-backend jsc`
//! and the engine is spawned with that flag (the engine must be built with
//! the matching feature, e.g. `cargo build --release -p kyvelix --features
//! jsrt/backend-jsc`). A caught-property-read stack probe classifies which
//! engine actually served the page, so a silently-fallen-back backend is
//! visible in the output instead of being assumed.
//!
//! Usage (from the workspace root):
//!   kyvelix-phases [--url http://127.0.0.1:8099/phases.html] [--port 9571]
//!                  [--engine /path/to/kyvelix] [--js-backend jsc]
//!                  [--label run-1] [--quiet-ms 250] [--paint-timeout-ms 5000]
//!                  [--engine-perf]
//!
//! `--corpus` switches to corpus mode (KYVELIX-W294A): the same per-phase
//! harness runs over the vendored-WPT fixture corpus served by the embedded
//! `WptServer`, one fresh engine per page, and the per-phase samples are
//! aggregated into median/p95 columns (elapsed + RSS) plus a per-page
//! summary table and an optional JSON dump — the wave-over-wave memory +
//! speed tracking format:
//!   kyvelix-phases --corpus [--pages 12] [--fixture-port 9572]
//!                  [--wpt-root third_party/wpt] [--json phases-wave.json]
//!                  [--label wave-294a] ...
//!
//! `--overhead` switches to A-to-Z overhead attribution (KYVELIX-W301A):
//! every millisecond and megabyte of one page run is attributed to a layer
//! — engine boot, CDP round trips, the document fetch, per-request
//! subresource fetches, HTML parse, script compile/eval, DCL pump, iframe
//! registration, GC, paint, settle — and each layer is categorized
//! network / rust / js-engine / cdp with RSS in MB. The evidence comes from
//! three engine-instrumentation streams the mode enables itself:
//! `KYVELIX_BOOT_PROFILE=1` (`[boot]` marks with epoch stamps, so even the
//! spawn → main-entry gap is measurable), `KYVELIX_PERF_TIMING=1`
//! (`[perf] commit` phase marks with per-mark RSS) and `KYVELIX_NET_TIMING=1`
//! (one `[net] <ms>ms <fg|bg> <url>` line per real subresource fetch).
//! `--url` may be repeated to attribute several sites in one run (one fresh
//! engine per site), and `--overhead --corpus` aggregates the same layers
//! over the vendored-WPT corpus:
//!   kyvelix-phases --overhead --url https://github.com --url https://news.ycombinator.com
//!   kyvelix-phases --overhead --corpus [--pages 12] [--json overhead-wave.json]
//!
//! `--traffic` (KYVELIX-W338A) turns the same run into a time-vs-CPU
//! attribution. Every layer's wall time is reported beside the engine's OWN
//! CPU burned inside that window — measured as `/proc/<pid>/stat`
//! utime+stime deltas taken by a 500 µs tracer thread, which is the only way
//! to see the engine's CPU INSIDE a window (the harness is single-threaded
//! and blocked on the CDP round trips). The per-site table then separates
//! the five things a wall-clock-only split conflates:
//!   (a) network wait      — document fetch + subresource fetches (Network events)
//!   (b) Rust CPU          — process boot, HTML parse, DOM synth, event synth
//!   (c) engine JS CPU     — script compile/eval/DCL pump (`[perf]` marks)
//!   (d) lifecycle/timer waits — iframe frame-wait poll, load-event tail, first paint
//!   (e) harness settle     — the harness's own settle window before the final RSS sample
//! plus the harness's CDP protocol round trips, so the buckets tile the whole
//! timeline exactly. `--traffic` implies `--overhead`:
//!   kyvelix-phases --traffic --url https://example.com --url https://news.ycombinator.com
//!
//! Env: WPT_ENGINE_BIN (engine pin), WPT_ENGINE_VLIMIT_KB (address-space cap,
//! 0 disables), WPT_ENGINE_LOG (engine stderr tee file),
//! KYVELIX_PHASES_CDP_PORT / KYVELIX_PHASES_FIXTURE_PORT (port defaults).
//!
//! Exits 0 when the full lifecycle was observed (frameStartedLoading,
//! domContentEventFired, loadEventFired and a non-empty paint) — in corpus
//! mode, on every page — 1 when a phase was never observed, 2 on a setup
//! error.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::json;
use testkit::engine_resolve;
use testkit::harness::{
    aggregate_corpus, aggregate_overhead, attribute_overhead_rows, attribute_phase_deltas,
    attribute_traffic_rows, classify_engine_stack, corpus_json, corpus_totals, evaluate_corpus,
    find_burst_event, find_burst_lifecycle_event, overhead_json, parse_boot_marks, parse_net_fetch,
    parse_perf_commit, parse_perf_eval, read_cpu_sample, read_rss_sample, render_boot_mark_table,
    render_corpus_page_table, render_corpus_table, render_net_fetch_table,
    render_overhead_corpus_table, render_overhead_site_table, render_overhead_table,
    render_phase_table, render_traffic_site_table, render_traffic_table, spawn_engine,
    summarize_net_requests, BurstEvent, CdpClient, CpuAttribution, CpuPoint, CpuTracer, NetFetch,
    CpuSample, OverheadClass, OverheadLayer, OverheadTimeline, PageOverhead, PagePhases,
    PageTraffic, PhaseSample, RssSample, PHASES_CORPUS_PATHS, CPU_SAMPLE_INTERVAL,
    ENGINE_PROBE_EXPR, epoch_us_now, traffic_json,
};
use testkit::harness::truncate_url;
use testkit::scrape::{wait_for_extraction, DEFAULT_EXTRACTION_EXPR};
use testkit::wpt_server::WptServer;

/// Default engine CDP port — distinct from the WPT runner (9443), the bench
/// gate (9333) and the soak (9555) so a concurrent runner cannot collide.
const DEFAULT_PHASES_CDP_PORT: u16 = 9571;

/// Default fixture-server port for `--corpus` mode. `WptServer` also binds
/// port+1 for the wptserve "second http port" behaviour, so 9572/9573 stays
/// clear of the CDP port (9571) and the soak's 9556/9557 pair.
const DEFAULT_PHASES_FIXTURE_PORT: u16 = 9572;

/// Default fixture URL: a python http.server serving the W292A fixture dir
/// (`python3 -m http.server 8099 --directory <fixture-dir>`).
const DEFAULT_FIXTURE_URL: &str = "http://127.0.0.1:8099/phases.html";

/// Burst quiet window: how long to keep reading after the last frame before
/// deciding the navigation's event burst is over. The engine commits a
/// navigation synchronously inside `Page.navigate`, so the whole lifecycle
/// normally arrives within a few ms; 250 ms is a generous fallback.
const DEFAULT_QUIET_MS: u64 = 250;

/// Settle time before the final RSS sample, so subresource fetches the
/// navigation kicked off have landed.
const SETTLE: Duration = Duration::from_millis(100);

struct PhasesConfig {
    /// One or more pages to navigate (repeatable `--url`; the first is the
    /// default fixture URL). Single-page mode runs each with a fresh engine.
    urls: Vec<String>,
    cdp_port: u16,
    /// Explicit engine binary (otherwise resolved like every other runner).
    engine: Option<String>,
    /// Extra `--js-backend <kind>` engine flag. Defaults to `"jsc"` (JSC is
    /// the measurement backend; QuickJS stays the jsrt fallback, not
    /// measured). `None` = engine default.
    js_backend: Option<String>,
    /// Run label printed above the table.
    label: String,
    quiet: Duration,
    /// Ask the engine for its own `[perf]` commit line (stderr).
    engine_perf: bool,
    /// `--overhead` (KYVELIX-W301A): attribute every ms and MB to a layer.
    /// Implies the engine-perf, boot-profile and net-timing instrumentation.
    overhead: bool,
    /// `--traffic` (KYVELIX-W338A): the time-vs-CPU attribution — every
    /// layer's wall time split by what the engine was doing (network wait /
    /// Rust CPU from `/proc/<pid>/stat` utime deltas / JS-engine CPU from
    /// the `[perf]` marks / lifecycle-timer waits / harness settle), with the
    /// five-bucket per-site table as the report. Implies `--overhead`.
    traffic: bool,
    /// `--corpus`: run the harness over the vendored-WPT corpus instead of
    /// the single `--url` page.
    corpus: bool,
    /// `--pages N`: first N corpus entries (None = the whole corpus).
    pages: Option<usize>,
    /// Fixture-server port for corpus mode.
    fixture_port: u16,
    /// Vendored WPT root served in corpus mode.
    wpt_root: PathBuf,
    /// `--json PATH`: write the corpus aggregate JSON there.
    json_out: Option<PathBuf>,
    /// KYVELIX-W375A: keep the old harness waits (body-child paint poll +
    /// fixed 100 ms settle sleep) as a reference. Without it the benchmark
    /// stops the instant the requested data is present.
    legacy_waits: bool,
    /// `--extract EXPR`: predicate for "requested data present" (default:
    /// non-empty body text).
    extract: Option<String>,
    /// Extraction predicate bound (ms).
    extract_timeout_ms: u64,
    /// Extraction predicate poll interval (ms; first check is immediate).
    extract_poll_ms: u64,
}

impl Default for PhasesConfig {
    fn default() -> Self {
        let env_port = |var: &str, dflt: u16| {
            std::env::var(var)
                .ok()
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(dflt)
        };
        Self {
            urls: vec![DEFAULT_FIXTURE_URL.to_string()],
            cdp_port: env_port("KYVELIX_PHASES_CDP_PORT", DEFAULT_PHASES_CDP_PORT),
            engine: None,
            js_backend: Some("jsc".to_string()),
            label: "run".to_string(),
            quiet: Duration::from_millis(DEFAULT_QUIET_MS),
            engine_perf: false,
            overhead: false,
            traffic: false,
            corpus: false,
            pages: None,
            fixture_port: env_port("KYVELIX_PHASES_FIXTURE_PORT", DEFAULT_PHASES_FIXTURE_PORT),
            wpt_root: PathBuf::from("third_party/wpt"),
            json_out: None,
            legacy_waits: false,
            extract: None,
            extract_timeout_ms: 10_000,
            extract_poll_ms: 2,
        }
    }
}

const USAGE: &str = "\
 kyvelix-phases — per-phase single-tab lifecycle timing (KYVELIX-W292A)

  --url URL           fixture page to navigate (repeatable: one fresh engine
                      per URL; default http://127.0.0.1:8099/phases.html)
  --port P            engine CDP port (default 9571, env KYVELIX_PHASES_CDP_PORT)
  --engine PATH       engine binary (default: WPT_ENGINE_BIN pin or newest build)
  --js-backend KIND   spawn the engine with --js-backend KIND (e.g. jsc)
  --label STR         run label printed above the table (default \"run\")
  --quiet-ms MS       event-burst quiet window (default 250)
  --engine-perf       set KYVELIX_PERF_TIMING=1 and print the engine [perf] lines
  --legacy-waits      reference mode: body-child paint poll + 100 ms settle
                      sleep (default stops when the requested data is present)
  --extract EXPR      JS predicate for \"requested data present\" (default:
                      non-empty body text)
  --extract-timeout-ms MS  extraction predicate bound (default 10000)
  --extract-poll-ms MS     extraction poll interval (default 2)

 overhead mode (KYVELIX-W301A) — attribute every ms and MB to a layer:
 --overhead          enable the A-to-Z attribution (implies --engine-perf plus
                      KYVELIX_BOOT_PROFILE=1 and KYVELIX_NET_TIMING=1); prints
                      the per-layer table (network / rust / js-engine / cdp),
                      the boot-mark breakdown, the per-request fetch table
                      and the W338A time-vs-CPU table per site
  --traffic           the time-vs-CPU attribution as the report (implies
                       --overhead): each layer's wall ms beside the engine CPU
                       (/proc/<pid>/stat utime+stime deltas) burned inside it,
                       summed per site into the five buckets - network wait,
                       rust CPU, JS-engine CPU, lifecycle/timer wait, harness
                       settle - plus the whole-run engine CPU

 corpus mode (KYVELIX-W294A) — the same harness over the vendored-WPT corpus:
  --corpus            run every corpus page (one fresh engine per page) and
                      aggregate median/p95 per phase + RSS
  --pages N           only the first N corpus entries (default: all 12)
  --fixture-port P    embedded WptServer port (default 9572, env KYVELIX_PHASES_FIXTURE_PORT)
  --wpt-root PATH     vendored WPT corpus root (default third_party/wpt)
  --json PATH         write the aggregate JSON (totals + phases + per-page rows)

  --help, -h          this help";

fn parse_args() -> Result<PhasesConfig> {
    let mut cfg = PhasesConfig::default();
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--url" => {
                i += 1;
                let url = args
                    .get(i)
                    .context("--url needs a URL")?
                    .to_string();
                // The first --url replaces the default fixture URL; further
                // ones append, so `--url A --url B` runs exactly A and B.
                if cfg.urls.len() == 1 && cfg.urls[0] == DEFAULT_FIXTURE_URL {
                    cfg.urls[0] = url;
                } else {
                    cfg.urls.push(url);
                }
            }
            "--port" => {
                i += 1;
                cfg.cdp_port = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .context("--port needs a port number")?;
            }
            "--engine" => {
                i += 1;
                cfg.engine = Some(args.get(i).context("--engine needs a path")?.to_string());
            }
            "--js-backend" => {
                i += 1;
                cfg.js_backend = Some(
                    args.get(i)
                        .context("--js-backend needs a backend name (e.g. jsc)")?
                        .to_string(),
                );
            }
            "--label" => {
                i += 1;
                cfg.label = args.get(i).context("--label needs a string")?.to_string();
            }
            "--quiet-ms" => {
                i += 1;
                let ms: u64 = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .context("--quiet-ms needs milliseconds")?;
                cfg.quiet = Duration::from_millis(ms);
            }
            "--engine-perf" => cfg.engine_perf = true,
            "--legacy-waits" => cfg.legacy_waits = true,
            "--extract" => {
                i += 1;
                cfg.extract = Some(
                    args.get(i)
                        .context("--extract needs a JS expression")?
                        .to_string(),
                );
            }
            "--extract-timeout-ms" => {
                i += 1;
                cfg.extract_timeout_ms = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .context("--extract-timeout-ms needs milliseconds")?;
            }
            "--extract-poll-ms" => {
                i += 1;
                cfg.extract_poll_ms = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .context("--extract-poll-ms needs milliseconds")?;
            }
            "--overhead" => cfg.overhead = true,
            "--traffic" => {
                cfg.traffic = true;
                cfg.overhead = true;
            }
            "--corpus" => cfg.corpus = true,
            "--pages" => {
                i += 1;
                cfg.pages = Some(
                    args.get(i)
                        .and_then(|s| s.parse().ok())
                        .context("--pages needs a positive integer")?,
                );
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
            "--json" => {
                i += 1;
                cfg.json_out = Some(PathBuf::from(
                    args.get(i).context("--json needs a path")?.as_str(),
                ));
            }
            "--help" | "-h" => {
                println!("{}", USAGE);
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument: {} ({})", other, USAGE),
        }
        i += 1;
    }
    Ok(cfg)
}

/// Fail fast when a stale engine still holds the CDP port.
fn ensure_port_free(port: u16) -> Result<()> {
    match std::net::TcpListener::bind(("127.0.0.1", port)) {
        Ok(_) => Ok(()),
        Err(_) => anyhow::bail!(
            "port {} is already bound — a stale kyvelix engine is likely still running \
             (find the PID with `ss -ltnp | grep :{}` and kill it)",
            port,
            port
        ),
    }
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[phases] argument error: {}\n{}", e, USAGE);
            std::process::exit(2);
        }
    };
    // Set before the runtime exists: the engine inherits the environment and
    // prints its own intra-commit `[perf]` marks when this is set.
    if cfg.engine_perf {
        std::env::set_var("KYVELIX_PERF_TIMING", "1");
    }
    // KYVELIX-W301A: `--overhead` implies all three instrumentation streams
    // — the commit marks, the boot profile (epoch-stamped `[boot]` marks) and
    // the per-request `[net]` lines. They are read-only engine probes, so
    // enabling them changes no engine behaviour.
    if cfg.overhead {
        std::env::set_var("KYVELIX_PERF_TIMING", "1");
        std::env::set_var("KYVELIX_BOOT_PROFILE", "1");
        std::env::set_var("KYVELIX_NET_TIMING", "1");
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[phases] failed to build the tokio runtime: {}", e);
            std::process::exit(2);
        }
    };
    let outcome = if cfg.overhead {
        if cfg.corpus {
            runtime.block_on(run_overhead_corpus(cfg))
        } else {
            runtime.block_on(run_overhead(cfg))
        }
    } else if cfg.corpus {
        runtime.block_on(run_corpus(cfg))
    } else {
        runtime.block_on(run_phases(cfg))
    };
    match outcome {
        Ok(report) => {
            if report.pass {
                println!("{}: PASS", report.verdict);
                std::process::exit(0);
            }
            for reason in &report.reasons {
                println!("{} FAIL: {}", report.verdict, reason);
            }
            println!("{}: FAIL", report.verdict);
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("[phases] ERROR: {:#}", e);
            std::process::exit(2);
        }
    }
}

/// The run verdict: `PHASES` for a single page, `PHASES-CORPUS` for corpus
/// mode, plus the per-failure reasons (empty on pass).
struct PhasesReport {
    verdict: &'static str,
    pass: bool,
    reasons: Vec<String>,
}

/// Resolve the engine binary once (shared provenance + staleness signals).
fn resolve_binary(cfg: &PhasesConfig) -> Result<String> {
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
    engine_resolve::announce(&resolution, "phases");
    Ok(resolution.path.clone())
}

/// One page's full run: spawn a FRESH engine, drive one tab through the
/// lifecycle, kill the engine. Corpus mode calls this once per fixture page,
/// so every page pays its own cold boot and its RSS is measured on its own
/// process (a shared engine would accumulate RSS across pages and make the
/// per-phase medians meaningless). `label` is the stable per-page key (the
/// corpus-relative path in corpus mode, the URL in single-page mode); `url`
/// is what the tab navigates to.
async fn drive_page(binary: &str, cfg: &PhasesConfig, label: &str, url: &str) -> Result<PageRun> {
    // Fail fast when a stale engine still holds the CDP port.
    ensure_port_free(cfg.cdp_port)?;

    let extra_args: Vec<&str> = match cfg.js_backend.as_deref() {
        Some(kind) => vec!["--js-backend", kind],
        None => Vec::new(),
    };
    let t_spawn = Instant::now();
    let mut engine_proc = spawn_engine(binary, cfg.cdp_port, &extra_args)?;
    let pid = engine_proc.pid;
    let spawn_epoch_us = engine_proc.spawn_epoch_us;
    // The REAL boot window: spawn → the "DevTools listening" banner. Reading
    // it here (rather than reusing the first phase sample, which also covers
    // the CDP round trips) is what keeps `engineBoot` from double-counting
    // `cdp:connect`/`cdp:enableDomains`/`cdp:createTarget`.
    let boot_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;
    // KYVELIX-W338A: the engine process is `exec`'d straight out of the
    // runner's `bash -c` line, so its `/proc/<pid>/stat` counters are
    // cumulative from this spawn. Reading them NOW measures the boot window
    // (exec + dynamic linking + runtime init) that a tracer started after
    // the handshake would miss entirely; it also seeds the series so the
    // very first tracer interval has a lower bound.
    let boot_cpu = read_cpu_sample(pid);
    let boot_cpu_epoch_us = epoch_us_now();
    println!(
        "[phases] {} — engine pid {} ready in {:.1} ms: {}",
        label, pid, boot_ms, engine_proc.ws_url
    );
    let epoch = t_spawn;
    // The CPU tracer runs for the whole tab drive (and the settle window),
    // reading the engine's utime/stime every CPU_SAMPLE_INTERVAL. Without it
    // the only CPU evidence would be at phase boundaries, and the fetch vs
    // commit split inside one `Page.navigate` RTT would be invisible.
    let tracer = if cfg.overhead {
        Some(CpuTracer::start(pid, CPU_SAMPLE_INTERVAL))
    } else {
        None
    };

    let ws_url = engine_proc.ws_url.clone();
    let result = drive_tab(cfg, pid, &ws_url, epoch, url, boot_ms).await;

    // Sample BEFORE the kill: /proc/<pid> disappears with the process, and a
    // post-mortem read would report a meaningless 0 MB.
    let final_sample = read_rss_sample(pid).unwrap_or(RssSample {
        rss_kb: 0,
        hwm_kb: 0,
    });
    // The filtered `[boot]`/`[perf]`/`[net]` capture survives the whole run
    // (the 8 KiB raw tail rolls the early boot marks off a chatty page).
    // `--overhead` reads the same capture even without `--engine-perf`: the
    // attribution IS the perf lines.
    let perf_lines: Vec<String> = if cfg.engine_perf || cfg.overhead {
        engine_proc.perf_lines()
    } else {
        Vec::new()
    };
    // Stop the tracer BEFORE the kill (a dead pid yields no samples) and
    // prepend the boot-window reading so the series covers spawn → settled.
    let (cpu_series, cpu_sample_interval_ms) = match tracer {
        Some(t) => {
            // The series starts at the spawn syscall with a ZERO counter (the
            // engine did not exist yet, so it had burned no CPU). Without
            // that first point the boot window — the only window that starts
            // before the first reading — has no covering pair and its CPU
            // would read as unmeasurable.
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
            series.extend(t.stop());
            (series, CPU_SAMPLE_INTERVAL.as_secs_f64() * 1000.0)
        }
        None => (Vec::new(), 0.0),
    };
    engine_proc.kill();

    let outcome = result?;
    let PageRunInner { phases, overhead } = build_page_run(
        cfg,
        label,
        url,
        pid,
        spawn_epoch_us,
        final_sample,
        &perf_lines,
        outcome,
        CpuAttribution::new(cpu_series, spawn_epoch_us),
        cpu_sample_interval_ms,
    );
    Ok(PageRun {
        phases,
        overhead,
        perf_lines,
    })
}

/// The pieces `drive_page` assembles into a [`PageRun`].
struct PageRunInner {
    phases: PagePhases,
    overhead: Option<PageOverhead>,
}

/// Turn one tab's raw outcome into the phase samples and (under `--overhead`)
/// the per-layer attribution. Split out of `drive_page` so the evidence
/// parsing stays a pure function of the captured lines.
fn build_page_run(
    cfg: &PhasesConfig,
    label: &str,
    url: &str,
    pid: u32,
    spawn_epoch_us: u64,
    final_sample: RssSample,
    perf_lines: &[String],
    outcome: PhasesOutcome,
    cpu: CpuAttribution,
    cpu_sample_interval_ms: f64,
) -> PageRunInner {
    let PhasesOutcome {
        samples,
        detected,
        missing,
        navigate_rtt_ms,
        events,
        cdp_connect_ms,
        cdp_enable_ms,
        cdp_create_ms,
        cdp_attach_ms,
        cdp_probe_ms,
        boot_ms,
        extraction_ms: _extraction_ms,
        dcl_ms: _dcl_ms,
        extraction_found: _extraction_found,
    } = outcome;
    let phases = PagePhases {
        path: label.to_string(),
        pid,
        detected,
        samples,
        final_rss_kb: final_sample.rss_kb,
        hwm_kb: final_sample.hwm_kb,
        missing,
    };
    let overhead = if cfg.overhead {
        Some(build_page_overhead(
            label,
            url,
            &phases,
            perf_lines,
            spawn_epoch_us,
            final_sample,
            OverheadTimeline {
                boot_ms,
                cdp_connect_ms,
                cdp_enable_ms,
                cdp_create_ms,
                cdp_attach_ms,
                cdp_probe_ms,
                navigate_rtt_ms,
                commit_ms: 0.0,
                load_event_ms: 0.0,
                // W375A: clean mode replaces the paint-poll window with the
                // extraction-ready window; legacy keeps firstPaint.
                first_paint_ms: 0.0,
                settled_ms: 0.0,
            },
            &events,
            cpu,
            cpu_sample_interval_ms,
            cfg.legacy_waits,
        ))
    } else {
        None
    };
    PageRunInner { phases, overhead }
}

/// A page's phase run plus the engine's own `[perf]` lines (empty unless
/// `--engine-perf`) and, under `--overhead`, the per-layer attribution.
struct PageRun {
    phases: PagePhases,
    overhead: Option<PageOverhead>,
    perf_lines: Vec<String>,
}

/// Assemble one page's overhead attribution from the phase samples, the
/// captured engine lines and the measured timeline. Pure: everything it
/// needs is passed in, so the parsing rules are unit-testable.
fn build_page_overhead(
    label: &str,
    url: &str,
    phases: &PagePhases,
    perf_lines: &[String],
    spawn_epoch_us: u64,
    final_sample: RssSample,
    mut timeline: OverheadTimeline,
    events: &[BurstEvent],
    cpu: CpuAttribution,
    cpu_sample_interval_ms: f64,
    legacy_waits: bool,
) -> PageOverhead {
    let sample_ms = |phase: &str| {
        phases
            .samples
            .iter()
            .find(|s| s.phase == phase)
            .map(|s| s.elapsed_ms)
            .unwrap_or(0.0)
    };
    let sample_rss_mb = |phase: &str| {
        phases
            .samples
            .iter()
            .find(|s| s.phase == phase)
            .map(|s| s.rss_kb as f64 / 1024.0)
            .unwrap_or(0.0)
    };

    // The engine's own commit line for THIS navigation: prefer the one whose
    // final URL matches (a redirect changes it), else the last one printed.
    let commit = perf_lines
        .iter()
        .rev()
        .find_map(|l| {
            let c = parse_perf_commit(l)?;
            if c.url == url {
                Some(c)
            } else {
                None
            }
        })
        .or_else(|| perf_lines.iter().rev().find_map(|l| parse_perf_commit(l)));
    timeline.commit_ms = commit.as_ref().map(|c| c.total_ms).unwrap_or(0.0);
    timeline.load_event_ms = sample_ms("loadEventFired");
    // W375A: clean mode attributes the post-navigate wait to the extraction
    // predicate (usually 0 ms — data already present), not to a paint poll;
    // legacy keeps the old firstPaint window. The fixed settle sleep is gone
    // in clean mode so rust:settle is 0.
    timeline.first_paint_ms = if legacy_waits {
        sample_ms("firstPaint")
    } else {
        sample_ms("extracted")
    };
    timeline.settled_ms = sample_ms("settled");

    let rows = attribute_overhead_rows(&timeline, commit.as_ref(), |phase| sample_rss_mb(phase));
    let boot_marks = parse_boot_marks(&perf_lines.join("\n"));
    let eval_line = perf_lines.iter().rev().find_map(|l| parse_perf_eval(l));
    let net_fetches: Vec<NetFetch> = perf_lines.iter().filter_map(|l| parse_net_fetch(l)).collect();
    let net_summary = summarize_net_requests(events);

    // What could NOT be attributed — printed in the table instead of being
    // silently assumed.
    let mut missing: Vec<&'static str> = phases.missing.clone();
    if commit.is_none() {
        missing.push("[perf] commit line absent");
    }
    if boot_marks.is_empty() {
        missing.push("[boot] marks absent");
    }
    // A page whose commit reports subresource fetches MUST have produced one
    // `[net]` line per fetch; a page with none (a self-contained WPT fixture)
    // legitimately produces none, so only the shortfall is a gap. A SURPLUS
    // is not a gap: the commit counter is a delta snapshotted when the
    // `[perf] commit` line prints, while the `[net]` capture is process-wide,
    // so fetches the page's JS fires after the commit (during the paint poll
    // / settle window) print a line the counter never saw. Those milliseconds
    // are already inside the `rust:firstPaint` / `rust:settle` rows.
    let expected_fetches = commit.as_ref().map(|c| c.net_fetches).unwrap_or(0);
    if (net_fetches.len() as u64) < expected_fetches {
        missing.push("per-request [net] lines incomplete");
    }
    if net_summary.requests == 0 {
        missing.push("no Network.* events");
    }

    // ---- KYVELIX-W338A: the time-vs-CPU attribution ------------------------
    // The same timeline the wall rows use, with the tracer's CPU attached to
    // each window, so "network wait" is wall-without-CPU rather than a label.
    let traffic = attribute_traffic_rows(&timeline, commit.as_ref(), |phase| sample_rss_mb(phase), &cpu);
    // The tracer must have produced at least one sample: without it every CPU
    // cell would be a silent "-", and the buckets would read as waits.
    if cpu.series.is_empty() {
        missing.push("engine CPU tracer produced no samples");
    }
    // A window the series cannot cover (the engine died mid-run and the
    // /proc reads stopped) is stated, not assumed to be 0 CPU.
    let unmeasured = traffic
        .iter()
        .filter(|r| r.cpu_ms.is_none() && r.wall_ms > 0.0)
        .count();
    if unmeasured > 0 {
        missing.push("engine CPU unattributable in some windows");
    }

    PageOverhead {
        label: label.to_string(),
        rows,
        traffic,
        cpu_series: cpu.series,
        cpu_sample_interval_ms,
        boot_marks,
        commit,
        eval_line,
        net_fetches,
        net_summary,
        milestones: phases
            .samples
            .iter()
            .map(|s| (s.phase, s.elapsed_ms))
            .collect(),
        spawn_epoch_us,
        final_rss_kb: final_sample.rss_kb,
        hwm_kb: final_sample.hwm_kb,
        missing,
        detected: phases.detected,
    }
}

/// Single-page mode: drive one tab through the lifecycle and print the
/// phase table. `true` when every phase was observed.
async fn run_phases(cfg: PhasesConfig) -> Result<PhasesReport> {
    let binary = resolve_binary(&cfg)?;
    let run = drive_page(&binary, &cfg, &cfg.urls[0], &cfg.urls[0]).await?;
    let page = run.phases;

    // ---- report --------------------------------------------------------------
    println!();
    println!("===== PHASE TABLE ({}) =====", cfg.label);
    println!("url:              {}", cfg.urls[0]);
    println!("engine:           {} (pid {})", binary, page.pid);
    println!(
        "js backend:       requested {} | stack probe: {}",
        cfg.js_backend.as_deref().unwrap_or("(engine default)"),
        page.detected
    );
    println!(
        "final RSS:        {:.1} MB (VmHWM {:.1} MB)",
        page.final_rss_kb as f64 / 1024.0,
        page.hwm_kb as f64 / 1024.0
    );
    let mut samples = page.samples;
    attribute_phase_deltas(&mut samples);
    print!("{}", render_phase_table(&samples));
    if !page.missing.is_empty() {
        println!("missing phases:   {}", page.missing.join(", "));
    }
    if cfg.engine_perf && !run.perf_lines.is_empty() {
        println!();
        println!("===== ENGINE [perf] LINES =====");
        for line in &run.perf_lines {
            println!("{}", line);
        }
    }
    Ok(PhasesReport {
        verdict: "PHASES",
        pass: page.missing.is_empty(),
        reasons: if page.missing.is_empty() {
            Vec::new()
        } else {
            vec![format!("missing phases: {}", page.missing.join(", "))]
        },
    })
}

/// Overhead mode (KYVELIX-W301A), single-page flavour: one fresh engine per
/// `--url`, every millisecond and megabyte attributed to a layer, then the
/// per-site comparison table. The engine is spawned with the three
/// instrumentation streams the attribution reads (`KYVELIX_BOOT_PROFILE=1`,
/// `KYVELIX_PERF_TIMING=1`, `KYVELIX_NET_TIMING=1`), all set in `main`
/// before the runtime exists.
async fn run_overhead(cfg: PhasesConfig) -> Result<PhasesReport> {
    let binary = resolve_binary(&cfg)?;
    let mut pages: Vec<PageOverhead> = Vec::with_capacity(cfg.urls.len());
    let mut backends: Vec<(&'static str, usize)> = Vec::new();
    for url in &cfg.urls {
        let run = drive_page(&binary, &cfg, url, url).await?;
        // The stack probe verdict travels with the phase run; keep it so the
        // table header can name the engine that actually served the page.
        match backends.iter_mut().find(|(b, _)| *b == run.phases.detected) {
            Some((_, n)) => *n += 1,
            None => backends.push((run.phases.detected, 1)),
        }
        let page = run
            .overhead
            .context("overhead attribution missing for the page run")?;
        let traffic = page.traffic_summary();
        println!(
            "[phases] {:<44} total {:>8.1} ms | net {:>7.1} | rust {:>7.1} | js {:>6.1} | cdp {:>5.1} ms | engCPU {:>7.1} ({:>4.1}%) | netwait {:>7.1} | rustcpu {:>6.1} | jscpu {:>6.1} | lifewait {:>7.1} | settle {:>6.1} ms | RSS {:>6.1} MB | js engine {}",
            truncate_url(&page.label, 44),
            page.total_ms(),
            category_ms(&page, OverheadLayer::Network),
            category_ms(&page, OverheadLayer::Rust),
            category_ms(&page, OverheadLayer::JsEngine),
            category_ms(&page, OverheadLayer::Cdp),
            traffic.engine_cpu_ms(),
            traffic.cpu_fraction() * 100.0,
            class_wall_ms(&traffic, OverheadClass::NetworkWait),
            class_cpu_ms(&traffic, OverheadClass::RustCpu),
            class_cpu_ms(&traffic, OverheadClass::JsEngineCpu),
            class_wall_ms(&traffic, OverheadClass::LifecycleWait),
            class_wall_ms(&traffic, OverheadClass::HarnessSettle),
            page.final_rss_kb as f64 / 1024.0,
            run.phases.detected,
        );
        pages.push(page);
    }

    println!();
    println!("===== OVERHEAD TABLE ({}) =====", cfg.label);
    println!("engine:           {} (default js backend unless --js-backend)", binary);
    let served: Vec<String> = backends
        .iter()
        .map(|(b, n)| format!("{} x{}", b, n))
        .collect();
    println!("js engine served: {}", served.join(", "));
    println!("pages:            {}", pages.len());
    for page in &pages {
        println!();
        println!("----- {} -----", page.label);
        if cfg.traffic {
            // The W338A report: every layer's wall time beside the engine's
            // own CPU, and the five buckets it sums into.
            print!("{}", render_traffic_table(&page.traffic));
        } else {
            print!("{}", render_overhead_table(&page.rows));
        }
        if !page.boot_marks.is_empty() {
            println!();
            print!(
                "{}",
                render_boot_mark_table(&page.boot_marks, page.spawn_epoch_us)
            );
        }
        if let Some(c) = &page.commit {
            println!();
            println!(
                "engine commit:    {} ({} B html, {} subresource fetches / {} ms)",
                truncate_url(&c.url, 60),
                c.html_bytes,
                c.net_fetches,
                c.net_ms
            );
            // The commit counter is a delta snapshotted at the commit line;
            // the `[net]` capture is process-wide. A surplus means the page's
            // JS kept fetching after the commit — inside the firstPaint /
            // settle rows, so still attributed, but worth stating.
            let surplus = page.net_fetches.len() as u64 - c.net_fetches;
            if surplus > 0 {
                println!(
                    "post-commit:       {} fetch(es) after the commit line — inside the firstPaint/settle rows",
                    surplus
                );
            }
        }
        if let Some(e) = &page.eval_line {
            println!(
                "engine eval:      {} scripts, {:.1} ms, {} KB",
                e.scripts, e.total_ms, e.bytes_kb
            );
        }
        if !page.net_fetches.is_empty() {
            println!();
            println!("per-request fetches ({}):", page.net_fetches.len());
            print!("{}", render_net_fetch_table(&page.net_fetches));
        }
        println!(
            "network summary:  {} requests ({} failed), {} KiB encoded, types: {}",
            page.net_summary.requests,
            page.net_summary.failed,
            page.net_summary.encoded_bytes / 1024,
            page.net_summary
                .by_type
                .iter()
                .map(|(t, n)| format!("{}={}", t, n))
                .collect::<Vec<_>>()
                .join(" ")
        );
        if !page.missing.is_empty() {
            println!("not attributed:   {}", page.missing.join(", "));
        }
    }
    println!();
    println!("===== OVERHEAD SITE TABLE ({}) =====", cfg.label);
    print!("{}", render_overhead_site_table(&pages));
    // ---- KYVELIX-W338A: the time-vs-CPU per-site table --------------------
    let traffic_pages: Vec<PageTraffic> = pages.iter().map(|p| p.traffic_summary()).collect();
    println!();
    println!(
        "===== TIME-VS-CPU SITE TABLE ({}) — engine CPU sampled every {:.3} ms from /proc/<pid>/stat utime+stime =====",
        cfg.label,
        traffic_pages
            .first()
            .map(|p| p.sample_interval_ms)
            .unwrap_or(0.0)
    );
    println!(
        "columns: netwait = wall in the network wait bucket | rustcpu/jscpu = the bucket's MEASURED engine CPU | lifewait = lifecycle/timer waits | settle = harness settle | engCPU = whole-run utime+stime"
    );
    print!(
        "{}",
        render_traffic_site_table(&traffic_pages)
    );
    if let Some(path) = &cfg.json_out {
        // `--traffic` dumps the time-vs-CPU shape; plain `--overhead` dumps
        // the layer shape (which also carries the traffic rows, so a wave
        // diff can read either without re-running the page).
        let doc = if cfg.traffic {
            traffic_json(&cfg.label, &traffic_pages)
        } else {
            overhead_json(&cfg.label, &pages)
        };
        std::fs::write(path, serde_json::to_string_pretty(&doc)?)
            .with_context(|| format!("writing the JSON to {}", path.display()))?;
        println!("json:             {}", path.display());
    }
    let unattributed: usize = pages.iter().map(|p| p.missing.len()).sum();
    Ok(PhasesReport {
        verdict: if cfg.traffic { "OVERHEAD-TRAFFIC" } else { "OVERHEAD" },
        pass: unattributed == 0,
        reasons: if unattributed == 0 {
            Vec::new()
        } else {
            vec![format!(
                "{} layer(s) could not be attributed across {} page(s)",
                unattributed,
                pages.len()
            )]
        },
    })
}

/// Overhead mode, corpus flavour (KYVELIX-W301A + W294A): the same per-layer
/// attribution over the vendored-WPT corpus, one fresh engine per page,
/// aggregated into median/p95 per layer.
async fn run_overhead_corpus(cfg: PhasesConfig) -> Result<PhasesReport> {
    let binary = resolve_binary(&cfg)?;
    if cfg.urls.len() != 1 || cfg.urls[0] != DEFAULT_FIXTURE_URL {
        println!("[phases] note: --url is ignored in --corpus mode");
    }
    if !cfg.wpt_root.exists() {
        anyhow::bail!(
            "--wpt-root {} does not exist — corpus mode serves vendored WPT fixtures from it",
            cfg.wpt_root.display()
        );
    }
    let server = WptServer::start_on_port(cfg.wpt_root.clone(), cfg.fixture_port)
        .await
        .context("starting the WPT fixture server")?;
    println!(
        "[phases] fixture server: http://127.0.0.1:{} (root {})",
        server.port(),
        cfg.wpt_root.display()
    );
    let corpus = corpus_entries(server.port(), cfg.pages)?;
    println!(
        "[phases] corpus: {} page(s) (of {} default)",
        corpus.len(),
        PHASES_CORPUS_PATHS.len()
    );

    let mut pages: Vec<PageOverhead> = Vec::with_capacity(corpus.len());
    let mut backends: Vec<(&'static str, usize)> = Vec::new();
    for (path, url) in &corpus {
        let run = drive_page(&binary, &cfg, path, url).await?;
        match backends.iter_mut().find(|(b, _)| *b == run.phases.detected) {
            Some((_, n)) => *n += 1,
            None => backends.push((run.phases.detected, 1)),
        }
        let page = run
            .overhead
            .context("overhead attribution missing for the page run")?;
        println!(
            "[phases] {:<40} total {:>8.1} ms | RSS {:>7.1} MB | {} | js engine {}",
            path,
            page.total_ms(),
            page.final_rss_kb as f64 / 1024.0,
            if page.missing.is_empty() {
                "complete".to_string()
            } else {
                format!("missing {}", page.missing.join(","))
            },
            run.phases.detected,
        );
        pages.push(page);
    }
    server.stop();

    let aggs = aggregate_overhead(&pages);
    println!();
    println!("===== OVERHEAD CORPUS TABLE ({}) =====", cfg.label);
    println!("engine:           {}", binary);
    let served: Vec<String> = backends
        .iter()
        .map(|(b, n)| format!("{} x{}", b, n))
        .collect();
    println!("js engine served: {}", served.join(", "));
    println!("pages:            {}", pages.len());
    print!("{}", render_overhead_corpus_table(&aggs));
    println!();
    print!("{}", render_overhead_site_table(&pages));
    // ---- KYVELIX-W338A: the time-vs-CPU per-site table --------------------
    let traffic_pages: Vec<PageTraffic> = pages.iter().map(|p| p.traffic_summary()).collect();
    println!();
    println!(
        "===== TIME-VS-CPU SITE TABLE ({}) — engine CPU sampled every {:.3} ms from /proc/<pid>/stat utime+stime =====",
        cfg.label,
        traffic_pages
            .first()
            .map(|p| p.sample_interval_ms)
            .unwrap_or(0.0)
    );
    print!("{}", render_traffic_site_table(&traffic_pages));
    if let Some(path) = &cfg.json_out {
        let doc = if cfg.traffic {
            traffic_json(&cfg.label, &traffic_pages)
        } else {
            overhead_json(&cfg.label, &pages)
        };
        std::fs::write(path, serde_json::to_string_pretty(&doc)?)
            .with_context(|| format!("writing the JSON to {}", path.display()))?;
        println!("json:             {}", path.display());
    }
    let unattributed: usize = pages.iter().map(|p| p.missing.len()).sum();
    Ok(PhasesReport {
        verdict: "OVERHEAD-CORPUS",
        pass: unattributed == 0,
        reasons: if unattributed == 0 {
            Vec::new()
        } else {
            vec![format!(
                "{} layer(s) could not be attributed across {} page(s)",
                unattributed,
                pages.len()
            )]
        },
    })
}

/// One page's total WALL ms in an attribution class (0 when the page has no
/// such row).
fn class_wall_ms(page: &PageTraffic, class: OverheadClass) -> f64 {
    page.rows
        .iter()
        .filter(|r| r.class == class)
        .map(|r| r.wall_ms)
        .sum()
}

/// One page's total MEASURED engine CPU ms in an attribution class.
fn class_cpu_ms(page: &PageTraffic, class: OverheadClass) -> f64 {
    page.rows
        .iter()
        .filter(|r| r.class == class)
        .filter_map(|r| r.cpu_ms)
        .sum()
}

/// One page's total ms in a category (0 when the page has no such row).
fn category_ms(page: &PageOverhead, cat: OverheadLayer) -> f64 {
    page.rows
        .iter()
        .filter(|r| r.category == cat)
        .map(|r| r.ms)
        .sum()
}

/// Corpus mode (KYVELIX-W294A): serve the vendored-WPT corpus from the
/// embedded `WptServer`, run the per-phase harness once per page (fresh
/// engine each time), and aggregate median/p95 per phase + RSS into a table
/// and an optional JSON dump for wave-over-wave tracking.
async fn run_corpus(cfg: PhasesConfig) -> Result<PhasesReport> {
    let binary = resolve_binary(&cfg)?;
    if cfg.urls.len() != 1 || cfg.urls[0] != DEFAULT_FIXTURE_URL {
        println!("[phases] note: --url is ignored in --corpus mode");
    }

    // ---- fixture server (vendored WPT corpus) ------------------------------
    if !cfg.wpt_root.exists() {
        anyhow::bail!(
            "--wpt-root {} does not exist — corpus mode serves vendored WPT fixtures from it",
            cfg.wpt_root.display()
        );
    }
    let server = WptServer::start_on_port(cfg.wpt_root.clone(), cfg.fixture_port)
        .await
        .context("starting the WPT fixture server")?;
    println!(
        "[phases] fixture server: http://127.0.0.1:{} (root {})",
        server.port(),
        cfg.wpt_root.display()
    );

    let corpus = corpus_entries(server.port(), cfg.pages)?;
    println!(
        "[phases] corpus: {} page(s) (of {} default)",
        corpus.len(),
        PHASES_CORPUS_PATHS.len()
    );

    // ---- one fresh engine per page -------------------------------------------
    let mut pages: Vec<PagePhases> = Vec::with_capacity(corpus.len());
    let mut perf: Vec<(String, Vec<String>)> = Vec::new();
    for (path, url) in &corpus {
        let run = drive_page(&binary, &cfg, path, url).await?;
        println!(
            "[phases] {:<40} total {:>8.1} ms | RSS {:>7.1} MB | {}",
            path,
            run.phases.total_ms(),
            run.phases.final_rss_kb as f64 / 1024.0,
            if run.phases.missing.is_empty() {
                "complete".to_string()
            } else {
                format!("missing {}", run.phases.missing.join(","))
            }
        );
        if cfg.engine_perf && !run.perf_lines.is_empty() {
            perf.push((path.clone(), run.perf_lines));
        }
        pages.push(run.phases);
    }
    server.stop();

    // ---- aggregate ------------------------------------------------------------
    let aggs = aggregate_corpus(&pages);
    let totals = corpus_totals(&pages);
    let (pass, reasons) = evaluate_corpus(&pages);

    println!();
    println!("===== PHASE CORPUS TABLE ({}) =====", cfg.label);
    println!("engine:           {}", binary);
    // Which backend actually served the pages (a silently-fallen-back
    // backend must be visible, not assumed).
    let mut backends: Vec<(&'static str, usize)> = Vec::new();
    for p in &pages {
        match backends.iter_mut().find(|(b, _)| *b == p.detected) {
            Some((_, n)) => *n += 1,
            None => backends.push((p.detected, 1)),
        }
    }
    let backend_summary = backends
        .iter()
        .map(|(b, n)| format!("{} {}/{}", b, n, pages.len()))
        .collect::<Vec<_>>()
        .join(", ");
    println!(
        "js backend:       requested {} | stack probe: {}",
        cfg.js_backend.as_deref().unwrap_or("(engine default)"),
        backend_summary
    );
    println!(
        "pages:            {} ({} complete, {} with missing phases)",
        totals.pages,
        totals.complete_pages,
        totals.pages - totals.complete_pages
    );
    print!("{}", render_corpus_table(&aggs));
    println!(
        "lifecycle total:  median {:>8.1} ms | p95 {:>8.1} ms | median RSS {:>7.1} MB (HWM {:>7.1} MB)",
        totals.median_total_ms,
        totals.p95_total_ms,
        totals.median_rss_kb as f64 / 1024.0,
        totals.median_hwm_kb as f64 / 1024.0,
    );
    println!();
    print!("{}", render_corpus_page_table(&pages));
    if let Some(path) = &cfg.json_out {
        let doc = corpus_json(&cfg.label, &pages, &aggs, &totals);
        std::fs::write(path, serde_json::to_string_pretty(&doc)?)
            .with_context(|| format!("writing the corpus JSON to {}", path.display()))?;
        println!("json:             {}", path.display());
    }
    if cfg.engine_perf {
        for (path, lines) in &perf {
            println!();
            println!("===== ENGINE [perf] LINES ({}) =====", path);
            for line in lines {
                println!("{}", line);
            }
        }
    }
    Ok(PhasesReport {
        verdict: "PHASES-CORPUS",
        pass,
        reasons,
    })
}

/// The corpus URL list: `PHASES_CORPUS_PATHS` served by the fixture server,
/// optionally truncated to the first `pages` entries.
fn corpus_entries(fixture_port: u16, pages: Option<usize>) -> Result<Vec<(String, String)>> {
    let total = PHASES_CORPUS_PATHS.len();
    let take = match pages {
        Some(n) => {
            if n == 0 {
                anyhow::bail!("--pages must be at least 1");
            }
            if n > total {
                anyhow::bail!(
                    "--pages {} exceeds the {} default corpus entries",
                    n,
                    total
                );
            }
            n
        }
        None => total,
    };
    Ok(PHASES_CORPUS_PATHS
        .iter()
        .take(take)
        .map(|p| {
            (
                (*p).to_string(),
                format!("http://127.0.0.1:{}/{}", fixture_port, p),
            )
        })
        .collect())
}

/// The observed run: phase samples, the stack-probe verdict, and the list of
/// lifecycle phases that never arrived. The W301A overhead fields are the
/// extra evidence `--overhead` needs (they cost nothing when unused: every
/// one is an `Instant` the driver already takes).
struct PhasesOutcome {
    samples: Vec<PhaseSample>,
    detected: &'static str,
    missing: Vec<&'static str>,
    /// `Page.navigate` round trip in ms (fetch + commit + CDP dispatch).
    navigate_rtt_ms: f64,
    /// The navigate command's trailing event burst (Network.* included).
    events: Vec<BurstEvent>,
    /// banner → CDP WebSocket connected, ms.
    cdp_connect_ms: f64,
    /// connected → browser-level domains enabled, ms.
    cdp_enable_ms: f64,
    /// enabled → `Target.createTarget` response, ms.
    cdp_create_ms: f64,
    /// createTarget → `Target.attachToTarget` response, ms.
    cdp_attach_ms: f64,
    /// attachToTarget → engine probe response, ms.
    cdp_probe_ms: f64,
    /// spawn → the engine's "DevTools listening" banner, ms. Measured by the
    /// caller when `spawn_engine` returns (NOT off the first phase sample,
    /// which also contains the CDP round trips and would double-count the
    /// `cdp:*` rows against `engineBoot`).
    boot_ms: f64,
    /// KYVELIX-W375A: clean time-to-correct-extraction (nav send -> data
    /// present, ms), DCL arrival offset (ms) and whether the predicate hit.
    extraction_ms: f64,
    dcl_ms: f64,
    extraction_found: bool,
}

async fn drive_tab(
    cfg: &PhasesConfig,
    pid: u32,
    ws_url: &str,
    epoch: Instant,
    url: &str,
    boot_ms: f64,
) -> Result<PhasesOutcome> {
    let mut samples: Vec<PhaseSample> = Vec::with_capacity(9);
    let rss = |pid: u32| read_rss_sample(pid).map(|s| s.rss_kb).unwrap_or(0);
    // KYVELIX-W338A: the engine's own cumulative CPU (utime+stime) at the
    // phase boundary, read from /proc/<pid>/stat right next to the RSS.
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

    // Browser-level domains (same set the soak enables).
    let t_enable = Instant::now();
    for method in ["Runtime.enable", "Page.enable", "Log.enable"] {
        cdp.call(method, json!({}), None).await?;
    }
    let mut cdp_enable_ms = t_enable.elapsed().as_secs_f64() * 1000.0;

    // ---- create + attach -----------------------------------------------------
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

    // Per-target domain enables (JSC world creation happens here). Measured
    // and folded into `cdp_enable_ms` so the overhead timeline places the
    // navigate start after it instead of misattributing this setup gap to
    // post-navigate waits (W375A).
    let t_session_enable = Instant::now();
    cdp.call("Runtime.enable", json!({}), Some(&session))
        .await?;
    cdp.call("Page.enable", json!({}), Some(&session))
        .await?;
    cdp_enable_ms += t_session_enable.elapsed().as_secs_f64() * 1000.0;
    push("runtimeEnable", Instant::now(), &mut samples);

    // ---- navigate (collect the lifecycle burst) ------------------------------
    // The engine commits a navigation synchronously inside Page.navigate, so
    // frameStartedLoading / domContentEventFired / loadEventFired all arrive
    // in this command's trailing burst. `until` lets the read stop as soon
    // as the terminal event lands instead of paying the quiet window.
    let nav_send = Instant::now();
    // W375A: stop the burst read as soon as `Page.loadEventFired` (the last
    // lifecycle event) arrives; requiring every lifecycle method made a
    // missing one burn the whole quiet window on the critical path.
    let outcome = cdp
        .call_collecting_events(
            "Page.navigate",
            json!({ "url": url }),
            Some(&session),
            cfg.quiet,
            &["Page.loadEventFired"],
        )
        .await?;
    if let Some(err) = outcome.response.get("errorText") {
        anyhow::bail!("Page.navigate error: {}", err);
    }
    let nav_response_at =
        nav_send + Duration::from_secs_f64(outcome.response_after_ms / 1000.0);
    push("navigate", nav_response_at, &mut samples);

    // ---- lifecycle phases from the burst -------------------------------------
    let mut missing: Vec<&'static str> = Vec::new();
    let mut dcl_arrival_ms = 0.0f64;
    for (phase, method) in [
        ("frameStartedLoading", "Page.frameStartedLoading"),
        ("domContentLoaded", "Page.domContentEventFired"),
        ("loadEventFired", "Page.loadEventFired"),
    ] {
        match find_burst_event(&outcome.events, method, Some(&session)) {
            Some(ev) => {
                if phase == "domContentLoaded" {
                    dcl_arrival_ms = ev.arrived_after_ms;
                }
                let at = nav_send + Duration::from_secs_f64(ev.arrived_after_ms / 1000.0);
                push(phase, at, &mut samples);
            }
            None => missing.push(phase),
        }
    }

    // ---- first paint from the browser's native lifecycle event --------------
    // The browser fires Page.lifecycleEvent with name "firstPaint" after DCL
    // and before load (KYVELIX-W304A). It arrives in the navigate burst, so
    // read it from there instead of polling the DOM. The clean scraping path
    // does not require or wait for paint.
    let mut painted = false;
    if let Some(ev) = find_burst_lifecycle_event(&outcome.events, "firstPaint", Some(&session)) {
        let at = nav_send + Duration::from_secs_f64(ev.arrived_after_ms / 1000.0);
        push("firstPaint", at, &mut samples);
        painted = true;
    }
    if !painted && cfg.legacy_waits {
        missing.push("firstPaint");
    }

    // ---- KYVELIX-W375A: event-driven time-to-correct-extraction -------------
    // Evaluate the extraction predicate immediately and return at the first
    // true — no paint poll, no artificial wait after the data is ready.
    let expr = cfg
        .extract
        .clone()
        .unwrap_or_else(|| DEFAULT_EXTRACTION_EXPR.to_string());
    let extraction = wait_for_extraction(
        &mut cdp,
        &session,
        &expr,
        nav_send,
        Duration::from_millis(cfg.extract_timeout_ms),
        Duration::from_millis(cfg.extract_poll_ms.max(1)),
    )
    .await;
    if extraction.found {
        let at = nav_send + Duration::from_secs_f64(extraction.ready_ms / 1000.0);
        push("extracted", at, &mut samples);
    } else if !cfg.legacy_waits {
        missing.push("extracted");
    }

    // ---- settled RSS ------------------------------------------------------------
    // The legacy reference sleeps the old fixed 100 ms window. The clean path
    // samples RSS immediately: there is nothing left to wait for.
    if cfg.legacy_waits {
        tokio::time::sleep(SETTLE).await;
    }
    push("settled", Instant::now(), &mut samples);

    // ---- engine fingerprint probe (off the critical path) -------------------
    // One caught property read names the JS engine that actually served the
    // page (a forced-but-unavailable backend falls back to QuickJS, and that
    // must be visible, not assumed). KYVELIX-W375A: this probe costs ~260 ms
    // on JSC (stack capture), so it runs AFTER every measurement — it can
    // never inflate navigate/DCL/extraction time. cdp_probe_ms is reported as
    // 0 in the attribution because it is not on the timeline.
    let _t_probe = Instant::now();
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
    let cdp_probe_ms = 0.0;

    Ok(PhasesOutcome {
        samples,
        detected,
        missing,
        navigate_rtt_ms: outcome.response_after_ms,
        events: outcome.events,
        cdp_connect_ms,
        cdp_enable_ms,
        cdp_create_ms,
        cdp_attach_ms,
        cdp_probe_ms,
        boot_ms,
        extraction_ms: extraction.ready_ms,
        dcl_ms: dcl_arrival_ms,
        extraction_found: extraction.found,
    })
}