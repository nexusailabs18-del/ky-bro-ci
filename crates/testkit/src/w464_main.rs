//! kyvelix-w464 — per-job CPU/time attribution harness (W464A).
//!
//! Usage:
//!   kyvelix-w464 [--fixtures static,scripted,replay,static20]
//!                [--targets quickjs,chrome,jsc] [--jobs 30] [--warmup 2]
//!                [--stderr-mode pipe|null|file] [--native-fastpath 0|1]
//!                [--newtab] [--skip-ready] [--extract-mode js|native]
//!                [--probe-deferred] [--no-perf]
//!                [--timeout-ms 30000] [--poll-ms 2] [--quiet-ms 20]
//!                [--grace-ms 1000] [--engine PATH] [--chrome PATH]
//!                [--env K=V]... [--label STR] [--json PATH]

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::json;

use testkit::engine_resolve;
use testkit::w425::SweepServer;
use testkit::w458::{ensure_fixtures, TargetKind, FIXTURE_ROOT};
use testkit::w464::{
    render_aux_table, render_phase_table, render_run_line, run_one, Config,
};

const USAGE: &str = "\
kyvelix-w464 — per-job CPU/time attribution (W464A)

  --fixtures LIST      comma list: static,scripted,replay,static20
  --targets LIST       comma list: quickjs,chrome,jsc (default quickjs,chrome)
  --jobs N             measured jobs per (target,fixture) (default 30)
  --warmup N           warmup jobs discarded (default 2)
  --stderr-mode MODE   pipe (harness reader) | null (/dev/null) | file
  --native-fastpath V  set KYVELIX_NATIVE_FASTPATH=V (0/1)
  --newtab             create/attach/close a fresh target per job
  --skip-ready         skip readiness wait (navigate + extract only)
  --extract-mode MODE  native (Kyvelix.extract for script-free pages, JS
                       fallback; default) | js (always STRUCTURED_EXPR)
  --probe-deferred     call Kyvelix.extract before/after readiness to read
                       deferred_js_dom (diagnostic; adds two CDP calls/job)
  --merge-probe        merge probe install into first combined check (W464A
                       measured no eval saving: first check sees tasks=1)
  --native-ready       (default) try Kyvelix.extract native readiness for
                       script-free pages (avoids Runtime.evaluate materialization)
  --no-native-ready    force the W453A JS readiness contract (no native probe)
  --no-perf            disable KYVELIX_PERF_TIMING / commit marks
  --timeout-ms MS      per-navigation/extraction timeout (default 30000)
  --poll-ms MS         readiness poll interval (default 2)
  --quiet-ms MS        W453A DOM-quiet window (default 20)
  --grace-ms MS        W453A quiesce grace (default 1000)
  --engine PATH        kyvelix engine binary
  --chrome PATH        Chrome-for-Testing binary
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
            "--jobs" => {
                cfg.jobs = need(i)?.parse().context("--jobs must be >= 1")?;
                if cfg.jobs == 0 {
                    anyhow::bail!("--jobs must be >= 1");
                }
                i += 2;
            }
            "--warmup" => {
                cfg.warmup = need(i)?.parse()?;
                i += 2;
            }
            "--stderr-mode" => {
                cfg.stderr_mode = need(i)?.to_string();
                if !matches!(cfg.stderr_mode.as_str(), "pipe" | "null" | "file") {
                    anyhow::bail!("--stderr-mode must be pipe, null or file");
                }
                i += 2;
            }
            "--native-fastpath" => {
                cfg.native_fastpath = Some(need(i)?.to_string());
                i += 2;
            }
            "--newtab" => {
                cfg.newtab = true;
                i += 1;
            }
            "--skip-ready" => {
                cfg.skip_ready = true;
                i += 1;
            }
            "--extract-mode" => {
                cfg.extract_mode = need(i)?.to_string();
                if !matches!(cfg.extract_mode.as_str(), "js" | "native") {
                    anyhow::bail!("--extract-mode must be js or native");
                }
                i += 2;
            }
            "--probe-deferred" => {
                cfg.probe_deferred = true;
                i += 1;
            }
            "--merge-probe" => {
                cfg.merge_probe = true;
                i += 1;
            }
            "--native-ready" => {
                cfg.native_ready = true;
                i += 1;
            }
            "--no-native-ready" => {
                cfg.native_ready = false;
                i += 1;
            }
            "--no-perf" => {
                cfg.perf = false;
                i += 1;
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
            "--engine" => {
                cfg.engine = Some(need(i)?.to_string());
                i += 2;
            }
            "--chrome" => {
                cfg.chrome = need(i)?.to_string();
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
            engine_resolve::announce(&res, "w464");
            Ok(res.path)
        }
        None => {
            let res = engine_resolve::resolve_engine_binary(
                engine_resolve::engine_env_pin().as_deref(),
                &engine_resolve::engine_candidate_paths(),
                Some(Path::new(engine_resolve::ENGINE_SOURCE_ROOT)),
                false,
            )?;
            engine_resolve::announce(&res, "w464");
            Ok(res.path)
        }
    }
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[w464] argument error: {e:#}\n{USAGE}");
            std::process::exit(2);
        }
    };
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
            eprintln!("[w464] engine resolve error: {e:#}");
            std::process::exit(2);
        }
    };
    if let Err(e) = ensure_fixtures(Path::new(FIXTURE_ROOT)) {
        eprintln!("[w464] fixture error: {e:#}");
        std::process::exit(2);
    }
    let server = match SweepServer::start(Path::new(FIXTURE_ROOT)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[w464] server error: {e:#}");
            std::process::exit(2);
        }
    };
    println!(
        "[w464] fixtures={} server=http://127.0.0.1:{} engine={}",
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
            eprintln!("[w464] runtime error: {e}");
            std::process::exit(2);
        }
    };
    let res: Result<()> = rt.block_on(async {
        let mut results = Vec::new();
        for target in &cfg.targets {
            for fixture in &cfg.fixtures {
                match run_one(&cfg, *target, fixture, &engine_bin, &server).await {
                    Ok(r) => {
                        println!("{}", render_run_line(&r));
                        results.push(r);
                    }
                    Err(e) => {
                        eprintln!("[w464] {} {} FAILED: {e:#}", target.key(), fixture);
                    }
                }
            }
        }
        println!();
        println!("===== W464A PER-JOB PHASE TABLE (ms; CPU = avg ms/job) =====");
        print!("{}", render_phase_table(&results));
        println!();
        println!("===== W464A AUX TABLE (setup/teardown/CDP JSON/stderr) =====");
        print!("{}", render_aux_table(&results));
        for r in &results {
            if !r.stderr_prefix_counts.is_empty() {
                let parts: Vec<String> = r
                    .stderr_prefix_counts
                    .iter()
                    .filter(|(_, c)| *c > 0)
                    .map(|(p, c)| format!("{}={}", p, c))
                    .collect();
                println!(
                    "[w464] stderr prefixes {} {}: {}",
                    r.target,
                    r.fixture,
                    parts.join(" ")
                );
            }
        }
        if let Some(path) = &cfg.json_out {
            let doc = json!({
                "label": cfg.label,
                "fixture_root": FIXTURE_ROOT,
                "engine": engine_bin,
                "config": {
                    "fixtures": cfg.fixtures,
                    "targets": cfg.targets.iter().map(|t| t.key()).collect::<Vec<_>>(),
                    "jobs": cfg.jobs,
                    "warmup": cfg.warmup,
                    "stderr_mode": cfg.stderr_mode,
                    "native_fastpath": cfg.native_fastpath,
                    "newtab": cfg.newtab,
                    "skip_ready": cfg.skip_ready,
                    "extract_mode": cfg.extract_mode,
                    "probe_deferred": cfg.probe_deferred,
                    "merge_probe": cfg.merge_probe,
                    "native_ready": cfg.native_ready,
                    "perf": cfg.perf,
                    "quiet_ms": cfg.quiet_ms,
                    "grace_ms": cfg.grace_ms,
                },
                "results": results,
            });
            std::fs::write(path, serde_json::to_string_pretty(&doc)?)
                .with_context(|| format!("write {path}"))?;
            println!();
            println!("[w464] json={} runs={} | W464A_DONE", path, results.len());
        } else {
            println!();
            println!("[w464] runs={} | W464A_DONE", results.len());
        }
        Ok(())
    });
    if let Err(e) = res {
        eprintln!("[w464] ERROR: {e:#}");
        std::process::exit(2);
    }
}
