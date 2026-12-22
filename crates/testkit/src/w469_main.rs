//! kyvelix-w469 — native readiness + native extraction default parity and
//! wiring harness (W469A).
//!
//! Usage:
//!   kyvelix-w469 [--engine PATH]
//!                [--fixtures static,static20,replay-static,replay-ssr,
//!                            replay-spa,hn,example,hn-live]
//!                [--timeout-ms 30000] [--label STR] [--json PATH]

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::json;

use testkit::engine_resolve;
use testkit::w425::SweepServer;
use testkit::w458::{ensure_fixtures, FIXTURE_ROOT as W458_ROOT};
use testkit::w469::{
    render_default_table, render_parity_table, run_default_case, run_parity_case,
    DefaultCaseResult, ParityResult,
};

const W405_ROOT: &str = "/tmp/opencode/w405a-fixtures";
const W425_ROOT: &str = "/tmp/opencode/w425a-fixtures";

const USAGE: &str = "\
kyvelix-w469 — native readiness + native extraction default parity (W469A)

  --engine PATH        kyvelix engine binary
  --fixtures LIST      comma list: static,static20,replay-static,replay-ssr,
                       replay-spa,hn,example,hn-live (default all)
  --timeout-ms MS      per-navigation/extraction timeout (default 30000)
  --label STR          label for the JSON document
  --json PATH          write full JSON document
  -h, --help";

struct Config {
    engine: Option<String>,
    fixtures: Vec<String>,
    timeout: Duration,
    label: String,
    json_out: Option<String>,
}

const ALL_FIXTURES: &[&str] = &[
    "static",
    "static20",
    "replay-static",
    "replay-ssr",
    "replay-spa",
    "hn",
    "example",
    "hn-live",
];

fn parse_args() -> Result<Config> {
    let mut cfg = Config {
        engine: None,
        fixtures: ALL_FIXTURES.iter().map(|s| s.to_string()).collect(),
        timeout: Duration::from_secs(30),
        label: "w469".to_string(),
        json_out: None,
    };
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        let need = |i: usize| -> Result<&str> {
            args.get(i + 1)
                .map(String::as_str)
                .with_context(|| format!("{} needs a value", args[i]))
        };
        match args[i].as_str() {
            "--engine" => {
                cfg.engine = Some(need(i)?.to_string());
                i += 2;
            }
            "--fixtures" => {
                cfg.fixtures = need(i)?
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect();
                if cfg.fixtures.is_empty() {
                    anyhow::bail!("--fixtures list is empty");
                }
                i += 2;
            }
            "--timeout-ms" => {
                cfg.timeout = Duration::from_millis(need(i)?.parse()?);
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
            engine_resolve::announce(&res, "w469");
            Ok(res.path)
        }
        None => {
            let res = engine_resolve::resolve_engine_binary(
                engine_resolve::engine_env_pin().as_deref(),
                &engine_resolve::engine_candidate_paths(),
                Some(Path::new(engine_resolve::ENGINE_SOURCE_ROOT)),
                false,
            )?;
            engine_resolve::announce(&res, "w469");
            Ok(res.path)
        }
    }
}

fn fixture_spec(
    name: &str,
    w458_port: u16,
    w405_static_port: u16,
    w405_ssr_port: u16,
    w405_spa_port: u16,
    w425_port: u16,
) -> Option<(String, &'static str)> {
    match name {
        "static" => Some((
            format!("http://127.0.0.1:{w458_port}/static/index.html"),
            "W458-STATIC-MARKER",
        )),
        "static20" => Some((
            format!("http://127.0.0.1:{w458_port}/static20/index.html"),
            "W458-STATIC20-MARKER",
        )),
        "replay-static" => Some((
            format!("http://127.0.0.1:{w405_static_port}/index.html"),
            "STATIC-FIXTURE-MARKER",
        )),
        "replay-ssr" => Some((
            format!("http://127.0.0.1:{w405_ssr_port}/index.html"),
            "SSR-CONTENT-MARKER",
        )),
        "replay-spa" => Some((
            format!("http://127.0.0.1:{w405_spa_port}/index.html"),
            "SPA-RENDERED-MARKER",
        )),
        "hn" => Some((
            format!("http://127.0.0.1:{w425_port}/hn/index.html"),
            "Hacker News",
        )),
        "example" => Some(("https://example.com/".to_string(), "Example Domain")),
        "hn-live" => Some(("https://news.ycombinator.com/".to_string(), "Hacker News")),
        _ => None,
    }
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[w469] argument error: {e:#}\n{USAGE}");
            std::process::exit(2);
        }
    };
    let engine_bin = match resolve_engine(&cfg) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[w469] engine resolve error: {e:#}");
            std::process::exit(2);
        }
    };
    if let Err(e) = ensure_fixtures(Path::new(W458_ROOT)) {
        eprintln!("[w469] fixture error: {e:#}");
        std::process::exit(2);
    }
    let s458 = match SweepServer::start(Path::new(W458_ROOT)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[w469] w458 server error: {e:#}");
            std::process::exit(2);
        }
    };
    // W405A fixtures use root-relative asset URLs (/assets/...), so each
    // fixture directory is served as its own root (like the replay harness).
    let mut s405 = Vec::new();
    for key in ["static", "ssr", "spa"] {
        let dir = Path::new(W405_ROOT).join(key);
        match SweepServer::start(&dir) {
            Ok(s) => s405.push(s),
            Err(e) => {
                eprintln!("[w469] w405/{key} server error: {e:#}");
                std::process::exit(2);
            }
        }
    }
    let s425 = match SweepServer::start(Path::new(W425_ROOT)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[w469] w425 server error: {e:#}");
            std::process::exit(2);
        }
    };
    println!(
        "[w469] engine={} fixtures={} | w458={} w405={}/{}/{} w425={}",
        engine_bin,
        cfg.fixtures.join(","),
        s458.port,
        s405[0].port,
        s405[1].port,
        s405[2].port,
        s425.port
    );
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[w469] runtime error: {e}");
            std::process::exit(2);
        }
    };
    let res: Result<bool> = rt.block_on(async {
        let mut parity: Vec<ParityResult> = Vec::new();
        let mut defaults: Vec<DefaultCaseResult> = Vec::new();
        for name in &cfg.fixtures {
            let Some((url, marker)) = fixture_spec(
                name,
                s458.port,
                s405[0].port,
                s405[1].port,
                s405[2].port,
                s425.port,
            ) else {
                eprintln!("[w469] unknown fixture: {name}");
                continue;
            };
            match run_parity_case(&engine_bin, name, &url, marker, cfg.timeout).await {
                Ok(r) => {
                    println!(
                        "[w469] parity {:<14} ok={} b/a_diffs={} native_vs_js_diffs={} hidden={} | nav {:.1} nb {:.1} js {:.1} na {:.1} ms",
                        r.fixture,
                        r.ok(),
                        r.before_after_diffs.len(),
                        r.native_vs_js_diffs.len(),
                        r.hidden_problems.len(),
                        r.nav_ms,
                        r.native_before_ms,
                        r.js_ms,
                        r.native_after_ms
                    );
                    for d in r.before_after_diffs.iter().chain(r.native_vs_js_diffs.iter()) {
                        println!("[w469]   DIFF {}: {}", r.fixture, d);
                    }
                    for d in &r.hidden_problems {
                        println!("[w469]   HIDDEN {}: {}", r.fixture, d);
                    }
                    parity.push(r);
                }
                Err(e) => {
                    eprintln!("[w469] parity {name} FAILED: {e:#}");
                    parity.push(ParityResult {
                        fixture: name.clone(),
                        url: url.clone(),
                        marker: marker.to_string(),
                        native_before: Default::default(),
                        native_after: Default::default(),
                        js: Default::default(),
                        js_structured: None,
                        before_after_diffs: Vec::new(),
                        native_vs_js_diffs: Vec::new(),
                        hidden_problems: Vec::new(),
                        nav_ms: 0.0,
                        native_before_ms: 0.0,
                        js_ms: 0.0,
                        native_after_ms: 0.0,
                        error: Some(format!("{e:#}")),
                    });
                }
            }
            match run_default_case(&engine_bin, name, &url, marker, cfg.timeout).await {
                Ok(r) => {
                    println!(
                        "[w469] default {:<14} ok={} path={} found={} quiescent={} checks={} deferred={:?}->{:?} | nav {:.1} rdy {:.1} ext {:.1} job {:.1} ms",
                        r.fixture,
                        r.ok(),
                        if r.native_path { "native" } else { "js" },
                        r.found,
                        r.quiescent,
                        r.checks,
                        r.deferred_before,
                        r.deferred_after,
                        r.nav_ms,
                        r.ready_ms,
                        r.extract_ms,
                        r.job_ms
                    );
                    defaults.push(r);
                }
                Err(e) => {
                    eprintln!("[w469] default {name} FAILED: {e:#}");
                    defaults.push(DefaultCaseResult {
                        fixture: name.clone(),
                        url: url.clone(),
                        marker: marker.to_string(),
                        native_path: false,
                        found: false,
                        quiescent: false,
                        checks: 0,
                        deferred_before: None,
                        deferred_after: None,
                        structured_ok: false,
                        nav_ms: 0.0,
                        ready_ms: 0.0,
                        extract_ms: 0.0,
                        job_ms: 0.0,
                        error: Some(format!("{e:#}")),
                    });
                }
            }
        }
        println!();
        println!("===== W469A PARITY TABLE (native vs JS-shim extraction) =====");
        print!("{}", render_parity_table(&parity));
        println!();
        println!("===== W469A DEFAULT READINESS WIRING (native-first, JS fallback) =====");
        print!("{}", render_default_table(&defaults));
        let parity_ok = parity.iter().all(|r| r.ok());
        let default_ok = defaults.iter().all(|r| r.ok());
        if let Some(path) = &cfg.json_out {
            let doc = json!({
                "label": cfg.label,
                "engine": engine_bin,
                "config": {
                    "fixtures": cfg.fixtures,
                    "timeout_ms": cfg.timeout.as_millis(),
                },
                "parity": parity,
                "defaults": defaults,
                "parity_ok": parity_ok,
                "default_ok": default_ok,
            });
            std::fs::write(path, serde_json::to_string_pretty(&doc)?)
                .with_context(|| format!("write {path}"))?;
            println!();
            println!("[w469] json={} | W469A_DONE", path);
        } else {
            println!();
            println!("[w469] parity_ok={} default_ok={} | W469A_DONE", parity_ok, default_ok);
        }
        Ok(parity_ok && default_ok)
    });
    match res {
        Ok(true) => std::process::exit(0),
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("[w469] ERROR: {e:#}");
            std::process::exit(2);
        }
    }
}
