//! kyvelix-w458 — deterministic jobs/sec benchmark + throughput attribution.
//!
//! Usage:
//!   kyvelix-w458 [--tabs 100] [--jobs N | --rounds R | --duration-ms MS]
//!                [--fixtures static,scripted,replay]
//!                [--targets quickjs,jsc,chrome]
//!                [--conn-mode per-tab|single] [--newtab] [--no-extract]
//!                [--engine PATH] [--chrome PATH]
//!                [--timeout-ms 30000] [--poll-ms 2] [--quiet-ms 20]
//!                [--grace-ms 1000] [--perf] [--reclaim-off] [--stderr-null]
//!                [--native-fastpath 0|1] [--env K=V]...
//!                [--label STR] [--json PATH]

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::json;

use testkit::engine_resolve;
use testkit::w425::SweepServer;
use testkit::w458::{
    ensure_fixtures, render_breakdown_table, render_perf_table, render_run_line, render_table,
    run_target, Config, TargetKind, FIXTURE_ROOT,
};

const USAGE: &str = "\
kyvelix-w458 — deterministic jobs/sec benchmark (W458A)

  --tabs N             tab pool size (default 100)
  --jobs N             total jobs (default tabs; one job per tab)
  --rounds R           jobs per tab (overrides --jobs: tabs*R)
  --duration-ms MS     fixed-duration mode (each tab loops until deadline)
  --fixtures LIST      comma list: static,scripted,replay,static20
                       (default static,scripted,replay)
  --targets LIST       comma list: quickjs,jsc,chrome (default all three)
  --conn-mode MODE     per-tab (one CDP connection per tab, concurrent) or
                       single (one connection, sequential; soak-style)
  --newtab             create/attach/close a fresh target per job
  --no-extract         skip readiness + extraction (soak wall: nav only)
  --engine PATH        kyvelix engine binary (default resolved like runners)
  --chrome PATH        Chrome-for-Testing binary
  --timeout-ms MS      per-navigation/extraction timeout (default 30000)
  --poll-ms MS         readiness poll interval (default 2)
  --quiet-ms MS        W453A DOM-quiet window (default 20)
  --grace-ms MS        W453A quiesce grace (default 1000)
  --perf               enable KYVELIX_PERF_TIMING and capture commit marks
                       (single-connection runs only)
  --reclaim-off        set KYVELIX_RECLAIM_RSS_MB/HEAP_MB=999999
  --stderr-null        spawn engine with stderr to /dev/null (debug-print cost)
  --native-fastpath V  set KYVELIX_NATIVE_FASTPATH=V (0/1)
  --no-native-ready    force the W453A JS readiness contract (no native probe)
  --extract-mode MODE  native (Kyvelix.extract for script-free pages, JS
                       fallback; default) | js (always STRUCTURED_EXPR)
  --env K=V            extra engine env (repeatable)
  --label STR          label for the JSON document
  --json PATH          write full JSON document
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
                .with_context(|| format!("{} needs a value", args[i]))
        };
        match args[i].as_str() {
            "--tabs" => {
                cfg.tabs = need(i)?.parse().context("--tabs must be >= 1")?;
                if cfg.tabs == 0 {
                    anyhow::bail!("--tabs must be >= 1");
                }
                i += 2;
            }
            "--jobs" => {
                cfg.jobs = Some(need(i)?.parse().context("--jobs must be >= 1")?);
                i += 2;
            }
            "--rounds" => {
                cfg.rounds = Some(need(i)?.parse().context("--rounds must be >= 1")?);
                i += 2;
            }
            "--duration-ms" => {
                cfg.duration_ms = Some(need(i)?.parse().context("--duration-ms must be >= 1")?);
                i += 2;
            }
            "--fixtures" => {
                cfg.fixtures = parse_list(
                    need(i)?,
                    |p| match p {
                        "static" | "static20" | "scripted" | "replay" => Some(p.to_string()),
                        _ => None,
                    },
                    "fixtures",
                )?;
                i += 2;
            }
            "--targets" => {
                cfg.targets = parse_list(need(i)?, TargetKind::parse, "targets")?;
                i += 2;
            }
            "--conn-mode" => {
                cfg.conn_mode = need(i)?.to_string();
                if !matches!(cfg.conn_mode.as_str(), "per-tab" | "single") {
                    anyhow::bail!("--conn-mode must be per-tab or single");
                }
                i += 2;
            }
            "--newtab" => {
                cfg.newtab = true;
                i += 1;
            }
            "--no-extract" => {
                cfg.no_extract = true;
                i += 1;
            }
            "--engine" => {
                cfg.engine = Some(need(i)?.to_string());
                i += 2;
            }
            "--chrome" => {
                cfg.chrome = need(i)?.to_string();
                i += 2;
            }
            "--timeout-ms" => {
                cfg.timeout = Duration::from_millis(need(i)?.parse()?);
                i += 2;
            }
            "--poll-ms" => {
                cfg.poll = Duration::from_millis(need(i)?.parse()?);
                i += 2;
            }
            "--quiet-ms" => {
                cfg.quiet_ms = need(i)?.parse()?;
                i += 2;
            }
            "--grace-ms" => {
                cfg.grace_ms = need(i)?.parse()?;
                i += 2;
            }
            "--perf" => {
                cfg.perf = true;
                i += 1;
            }
            "--reclaim-off" => {
                cfg.reclaim_off = true;
                i += 1;
            }
            "--stderr-null" => {
                cfg.stderr_null = true;
                i += 1;
            }
            "--native-fastpath" => {
                cfg.native_fastpath = Some(need(i)?.to_string());
                i += 2;
            }
            "--no-native-ready" => {
                cfg.native_ready = false;
                i += 1;
            }
            "--extract-mode" => {
                cfg.extract_mode = need(i)?.to_string();
                if !matches!(cfg.extract_mode.as_str(), "js" | "native") {
                    anyhow::bail!("--extract-mode must be js or native");
                }
                i += 2;
            }
            "--env" => {
                let kv = need(i)?;
                let (k, v) = kv.split_once('=').context("--env needs K=V")?;
                cfg.extra_env.push((k.to_string(), v.to_string()));
                i += 2;
            }
            "--label" => {
                cfg.label = need(i)?.to_string();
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
            engine_resolve::announce(&res, "w458");
            Ok(res.path)
        }
        None => {
            let res = engine_resolve::resolve_engine_binary(
                engine_resolve::engine_env_pin().as_deref(),
                &engine_resolve::engine_candidate_paths(),
                Some(Path::new(engine_resolve::ENGINE_SOURCE_ROOT)),
                false,
            )?;
            engine_resolve::announce(&res, "w458");
            Ok(res.path)
        }
    }
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[w458] argument error: {e:#}\n{USAGE}");
            std::process::exit(2);
        }
    };
    // Chrome-for-Testing needs the bundled libs on LD_LIBRARY_PATH.
    let libs = "/mnt/sharedata/tmp/chrome-bench-adNjxU/libs/usr/lib/x86_64-linux-gnu";
    if Path::new(libs).exists() {
        let cur = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
        if !cur.split(':').any(|p| p == libs) {
            let next = if cur.is_empty() {
                libs.to_string()
            } else {
                format!("{libs}:{cur}")
            };
            std::env::set_var("LD_LIBRARY_PATH", next);
        }
    }
    let engine_bin = match resolve_engine(&cfg) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[w458] engine resolve error: {e:#}");
            std::process::exit(2);
        }
    };
    if let Err(e) = ensure_fixtures(Path::new(FIXTURE_ROOT)) {
        eprintln!("[w458] fixture error: {e:#}");
        std::process::exit(2);
    }
    let server = match SweepServer::start(Path::new(FIXTURE_ROOT)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[w458] server error: {e:#}");
            std::process::exit(2);
        }
    };
    println!(
        "[w458] fixtures={} server=http://127.0.0.1:{} engine={}",
        FIXTURE_ROOT, server.port, engine_bin
    );

    let workers = std::thread::available_parallelism()
        .map(|n| n.get().min(8))
        .unwrap_or(4);
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[w458] runtime error: {e}");
            std::process::exit(2);
        }
    };

    let res: Result<()> = rt.block_on(async {
        let mut results = Vec::new();
        for target in &cfg.targets {
            match run_target(&cfg, *target, &engine_bin, &server).await {
                Ok(r) => {
                    println!("{}", render_run_line(&r));
                    results.push(r);
                }
                Err(e) => {
                    eprintln!("[w458] target {} FAILED: {e:#}", target.key());
                }
            }
        }
        println!();
        println!("===== W458A JOBS/SEC TABLE =====");
        print!("{}", render_table(&results));
        println!();
        println!("===== W458A PER-JOB BREAKDOWN (ms) =====");
        print!("{}", render_breakdown_table(&results));
        let perf_table = render_perf_table(&results);
        if perf_table.lines().count() > 1 {
            println!();
            println!("===== W458A ENGINE [perf] COMMIT MARKS (median ms) =====");
            print!("{}", perf_table);
        }
        if let Some(path) = &cfg.json_out {
            let doc = json!({
                "label": cfg.label,
                "fixture_root": FIXTURE_ROOT,
                "engine": engine_bin,
                "config": {
                    "tabs": cfg.tabs,
                    "jobs": cfg.jobs,
                    "rounds": cfg.rounds,
                    "duration_ms": cfg.duration_ms,
                    "fixtures": cfg.fixtures,
                    "conn_mode": cfg.conn_mode,
                    "newtab": cfg.newtab,
                    "no_extract": cfg.no_extract,
                    "perf": cfg.perf,
                    "reclaim_off": cfg.reclaim_off,
                    "stderr_null": cfg.stderr_null,
                    "native_fastpath": cfg.native_fastpath,
                    "native_ready": cfg.native_ready,
                    "extract_mode": cfg.extract_mode,
                    "quiet_ms": cfg.quiet_ms,
                    "grace_ms": cfg.grace_ms,
                },
                "results": results,
            });
            std::fs::write(path, serde_json::to_string_pretty(&doc)?)
                .with_context(|| format!("write {path}"))?;
            println!();
            println!("[w458] json={} runs={} | W458A_DONE", path, results.len());
        } else {
            println!();
            println!("[w458] runs={} | W458A_DONE", results.len());
        }
        Ok(())
    });
    if let Err(e) = res {
        eprintln!("[w458] ERROR: {e:#}");
        std::process::exit(2);
    }
}
