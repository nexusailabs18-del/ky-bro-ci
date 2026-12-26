mod cli;
mod aot_baked;
mod boot;
mod build_info;
mod memguard;
mod ready;
mod scrape;
mod shutdown;
// KYVELIX-WKA42: test-only module (discovery ↔ wire ↔ JS UA agreement gate).
#[cfg(test)]
mod ua_gate;
mod worker_main;

use anyhow::Result;
use clap::Parser;
use tracing_subscriber::{EnvFilter, fmt};

use cli::Cli;
use boot::BootContext;
use shutdown::ShutdownHandle;

// KYVELIX-W287A — Windows link shim for glibc's `mallopt`.
//
// `crates/cdp/src/dispatch.rs` (KYVELIX-DOM37) registers a `.init_array`
// constructor that calls `mallopt(M_ARENA_MAX, 4)` with no `cfg` gate, so the
// symbol is referenced on every target — including x86_64-pc-windows-gnu, where
// glibc does not exist and the final link fails with `undefined reference to
// mallopt`. The proper fix belongs in cdp (gate that static on
// `target_os = "linux"`, exactly like `server.rs::tune_glibc_allocator` already
// does); until it lands, the bin crate provides the symbol so `make windows`
// links. A no-op is semantically correct here: the arena cap tunes glibc's
// per-thread malloc arenas and MinGW's heap has none.
#[cfg(target_os = "windows")]
#[no_mangle]
pub extern "C" fn mallopt(_param: i32, _value: i32) -> i32 {
    1 // glibc returns 1 on success; keep callers' expected control flow.
}

/// KYVELIX-W72A: env-gated boot-phase timing (KYVELIX_PERF_TIMING=1) so the
/// fixed cost between process entry and CDP-ready is measurable per phase.
///
/// KYVELIX-W277A: `KYVELIX_BOOT_PROFILE=1` enables the same marks and adds a
/// UNIX-epoch-microsecond stamp (`@<epoch_us>`) to each line, so an external
/// harness can subtract its own spawn timestamp and measure even the
/// process-spawn → main-entry gap (exec + dynamic linking), which no
/// in-process clock can see. Both flags are off by default; the default boot
/// prints nothing extra.
pub(crate) fn boot_mark(t0: std::time::Instant, phase: &str) {
    // KYVELIX-W476A: resolve the profiling mode once per process instead of
    // two getenv lookups on every mark (15+ marks per boot).
    // 0 = off, 1 = KYVELIX_PERF_TIMING, 2 = KYVELIX_BOOT_PROFILE.
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    let mode = *MODE.get_or_init(|| {
        if std::env::var_os("KYVELIX_BOOT_PROFILE").is_some() {
            2
        } else if std::env::var_os("KYVELIX_PERF_TIMING").is_some() {
            1
        } else {
            0
        }
    });
    if mode == 0 {
        return;
    }
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    if mode == 2 {
        let epoch_us = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros())
            .unwrap_or(0);
        eprintln!("[boot] {phase} {ms:.3}ms @{epoch_us}");
    } else {
        eprintln!("[boot] {phase} {ms:.3}ms");
    }
}

fn main() -> Result<()> {
    let t0 = std::time::Instant::now();
    // KYVELIX-W277A: first in-process mark. Everything between the harness's
    // spawn timestamp and this line is exec + dynamic-link cost, measurable
    // only against the `@<epoch_us>` stamp under KYVELIX_BOOT_PROFILE=1.
    boot_mark(t0, "main_entry");
    // KYVELIX-W476A: fast paths for pure queries that need no clap Command
    // construction. clap prints "kyvelix <version>" and exits 0 when the
    // first argument is --version/-V (even with trailing args), and
    // --build-info is a pure query when it is the only argument.
    {
        let mut args = std::env::args_os();
        let _prog = args.next();
        let first = args.next();
        let second = args.next();
        if let Some(a) = first.as_deref().and_then(|s| s.to_str()) {
            if a == "--version" || a == "-V" {
                println!("kyvelix {}", build_info::version());
                return Ok(());
            }
            if a == "--build-info" && second.is_none() {
                println!("{}", build_info::json());
                return Ok(());
            }
        }
    }
    // clap auto-handles --version (prints "kyvelix <version>" and exits)
    let cli = Cli::parse();
    boot_mark(t0, "clap_parse");

    // KYVELIX-WKA39: the operator scrape loop. Dispatched before tracing and
    // the engine boot: stdout is reserved for JSONL records, so this path must
    // not install a stdout-writing tracing subscriber or start a CDP server.
    // Each URL is scraped by a child `kyvelix` engine (see scrape::engine), so
    // the server path below is unchanged and every existing flag still works.
    if let Some(cmd) = cli.command.clone() {
        return match cmd {
            scrape::ScrapeCommand::Scrape(args) => scrape::run(args),
        };
    }

    // KYVELIX-W186A: `--build-info` prints the deterministic build stamp
    // (JSON) and exits before any engine, tracing or runtime work — it is a
    // pure query about the binary, so it must stay side-effect free and fast.
    if cli.build_info {
        println!("{}", build_info::json());
        return Ok(());
    }

    // KYVELIX-W179A: mirror `--aot-baked-blob` into KYVELIX_AOT_BAKED_BLOB
    // before anything else can initialize an engine. The AOT engine reads
    // that variable exactly once per process (from `AotEngine::new` inside
    // `BackendSelector::new`, i.e. during `BootContext::new`), so a later
    // write would be silently ignored — and the process is still
    // single-threaded here, the only safe time to touch the environment.
    let aot_baked_blob = aot_baked::export_env(&cli);
    boot_mark(t0, "aot_baked_blob_env");

    // KYVELIX-W476A: for the common plain level (--log-level info/warn/...)
    // with no RUST_LOG, use a static LevelFilter instead of parsing an
    // EnvFilter directive string (same filtering semantics, fewer allocs).
    // KYVELIX-W564A: when a ready file is requested, wrap the fmt subscriber
    // with `CdpListeningLayer` (registry + per-layer filter keeps the fmt
    // output/filtering identical) so ready.rs can wake on the CDP bind event
    // instead of polling. The default no-ready-file boot path is unchanged.
    let ready_signal = ready::resolve_path(&cli).is_some();
    if std::env::var_os("RUST_LOG").is_none() {
        use tracing_subscriber::filter::LevelFilter;
        let level = match cli.log_level.as_str() {
            "off" => Some(LevelFilter::OFF),
            "error" => Some(LevelFilter::ERROR),
            "warn" => Some(LevelFilter::WARN),
            "info" => Some(LevelFilter::INFO),
            "debug" => Some(LevelFilter::DEBUG),
            "trace" => Some(LevelFilter::TRACE),
            _ => None,
        };
        if ready_signal {
            use tracing_subscriber::Layer as _;
            use tracing_subscriber::layer::SubscriberExt as _;
            use tracing_subscriber::util::SubscriberInitExt as _;
            match level {
                Some(l) => tracing_subscriber::registry()
                    .with(tracing_subscriber::fmt::layer().with_filter(l))
                    .with(ready::CdpListeningLayer)
                    .init(),
                None => tracing_subscriber::registry()
                    .with(
                        tracing_subscriber::fmt::layer()
                            .with_filter(EnvFilter::new(cli.log_level.clone())),
                    )
                    .with(ready::CdpListeningLayer)
                    .init(),
            }
        } else {
            match level {
                Some(l) => fmt().with_max_level(l).init(),
                None => fmt().with_env_filter(EnvFilter::new(cli.log_level.clone())).init(),
            }
        }
    } else {
        let filter = EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new(cli.log_level.clone()));
        if ready_signal {
            use tracing_subscriber::Layer as _;
            use tracing_subscriber::layer::SubscriberExt as _;
            use tracing_subscriber::util::SubscriberInitExt as _;
            tracing_subscriber::registry()
                .with(tracing_subscriber::fmt::layer().with_filter(filter))
                .with(ready::CdpListeningLayer)
                .init();
        } else {
            fmt().with_env_filter(filter).init();
        }
    }
    boot_mark(t0, "tracing_init");

    // KYVELIX-W771A: arm the process memory watchdog BEFORE the runtime and
    // the engine exist, so a boot-path blow-up is caught too. Default off
    // (`KYVELIX_MAX_RSS_MB` unset or 0) — the default boot is unchanged, and
    // an explicit 0 stays off.
    let mem_cfg = memguard::Config::resolve(cli.mem_limit_mb);
    if mem_cfg.enabled() {
        // One grep-able line at boot so a scraper/operator can see the guard
        // is live and what it will enforce.
        eprintln!(
            "[memguard] armed: rss_limit={} MiB hard={} MiB vsz_limit={} MiB interval={} ms grace={} ms (pid {})",
            mem_cfg.rss_limit / (1024 * 1024),
            mem_cfg.rss_limit / (1024 * 1024) * mem_cfg.hard_pct / 100,
            mem_cfg.vsz_limit / (1024 * 1024),
            mem_cfg.interval.as_millis(),
            mem_cfg.grace.as_millis(),
            std::process::id(),
        );
    } else if cli.mem_limit_mb == Some(0) {
        eprintln!(
            "[memguard] disabled by --mem-limit-mb 0; recommended {} MiB (KYVELIX_MAX_RSS_MB) for an extraction fleet",
            memguard::DEFAULT_RECOMMENDED_MB
        );
    }
    let memguard_guard = memguard::arm(mem_cfg);
    boot_mark(t0, "memguard_arm");

    // KYVELIX-W771A: bounded watchdog self-check (`--memguard-selftest MB`,
    // hidden). Exits non-zero only when the guard stayed silent.
    if let Some(code) = memguard::selftest_if_requested(cli.memguard_selftest) {
        std::process::exit(code);
    }

    // KYVELIX-W72A: build the runtime manually (instead of #[tokio::main]) so
    // the runtime-construction cost is visible and the worker count is
    // tunable via KYVELIX_TOKIO_WORKERS. Default: min(cores, 4) — spawning 12
    // worker threads costs ~1.4 ms of cold boot vs ~1.1 ms at 8 (measured
    // [boot] tokio_runtime_build); KYVELIX-W476A lowered the default cap to
    // 4 (measured ~0.3-0.6 ms less runtime build + 4 fewer eager threads /
    // stacks). JS execution and blocking net fetches run on the blocking
    // pool / dedicated threads, so 4 async workers still drive CDP
    // connections + net futures on the target VPS class; set
    // KYVELIX_TOKIO_WORKERS=8 to restore the old default.
    let workers = std::env::var("KYVELIX_TOKIO_WORKERS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get().min(4))
                .unwrap_or(4)
        });
    // KYVELIX-W508A: the W91A 16 MiB worker-stack workaround is removed now
    // that jsrt's `RuntimeInner::refresh_stack_top` re-points QuickJS's
    // `stack_limit` on shallower same-thread evals (W504A), so the stack
    // guard fires before the real stack bottom on tokio's default 2 MiB
    // worker stacks. KYVELIX_WORKER_STACK_MB>0 remains as an explicit
    // override (default 0 = tokio default stack size).
    let worker_stack_mb = std::env::var("KYVELIX_WORKER_STACK_MB")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut rt_builder = tokio::runtime::Builder::new_multi_thread();
    rt_builder.worker_threads(workers);
    if worker_stack_mb > 0 {
        rt_builder.thread_stack_size(worker_stack_mb * 1024 * 1024);
    }
    let rt = rt_builder.enable_all().build()?;
    boot_mark(t0, "tokio_runtime_build");

    // KYVELIX-W771A: the watchdog's breach notification, if it is armed.
    let mem_breach = memguard_guard.as_ref().map(|g| g.breach.clone());
    let mem_rss_limit = mem_cfg.rss_limit;

    rt.block_on(async move {
        boot_mark(t0, "runtime_entered");
        let boot = BootContext::new(cli, aot_baked_blob).await?;
        boot_mark(t0, "boot_context");
        let mut shutdown = ShutdownHandle::new(boot.browser.clone());

        // KYVELIX-W771A: a memory breach is a third shutdown cause, and it is
        // NOT a normal shutdown. On a breach we log the precise failure,
        // close the browser (every in-flight navigation/target then fails
        // with the engine's ordinary "browser closed" error) and exit with
        // the distinctive memguard code instead of letting the kernel pick a
        // victim. The monitor thread's hard path can still `_exit` us first
        // if memory keeps climbing during the close.
        let cause = match mem_breach {
            Some(breach) => tokio::select! {
                _ = boot.run() => ShutdownCause::EngineStopped,
                _ = shutdown.wait_for_signal() => ShutdownCause::Signal,
                _ = breach.notified() => ShutdownCause::MemoryLimit,
            },
            None => tokio::select! {
                _ = boot.run() => ShutdownCause::EngineStopped,
                _ = shutdown.wait_for_signal() => ShutdownCause::Signal,
            },
        };

        match cause {
            ShutdownCause::MemoryLimit => {
                let rss = memguard::current_rss_bytes() / (1024 * 1024);
                let peak = memguard::peak_rss_bytes() / (1024 * 1024);
                let limit = mem_rss_limit / (1024 * 1024);
                tracing::error!(
                    "[memguard] memory limit exceeded: rss={rss} MiB peak={peak} MiB \
                     limit={limit} MiB — failing in-flight navigations/targets, closing \
                     browser, exit {}",
                    memguard::EXIT_MEMGUARD
                );
                eprintln!(
                    "[memguard] FAIL rss={rss} MiB peak={peak} MiB limit={limit} MiB \
                     action=close-browser exit={}",
                    memguard::EXIT_MEMGUARD
                );
                // 3 s budget: enough for the browser close to fail the
                // in-flight work, short enough that a still-growing process
                // cannot reach the host's memory before we are gone.
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    shutdown.initiate(),
                )
                .await;
                // Diverging tail expression: the match arm's type is `!`,
                // which unifies with the normal-shutdown arm's Result.
                unsafe { libc::_exit(memguard::EXIT_MEMGUARD) }
            }
            other => {
                if matches!(other, ShutdownCause::Signal) {
                    tracing::info!("Shutdown signal received");
                }
                shutdown.initiate().await?;
                Ok(())
            }
        }
    })
}

/// KYVELIX-W771A: why the main loop stopped.
enum ShutdownCause {
    /// The engine's own `run()` future completed.
    EngineStopped,
    /// Ctrl-C / SIGTERM.
    Signal,
    /// The memory watchdog tripped (soft breach; the hard path exits from
    /// the monitor thread itself).
    MemoryLimit,
}