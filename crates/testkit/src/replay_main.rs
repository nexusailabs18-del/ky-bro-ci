//! kyvelix-replay — KYVELIX-W405A deterministic 3-mode local replay.
//!
//!   kyvelix-replay [--engine PATH] [--fixtures DIR] [--runs 5]
//!                  [--port-base 9620] [--js-backend jsc]
//!                  [--timeout-ms 30000] [--poll-ms 2] [--sellte-ms 250]
//!                  [--json PATH]
//!
//! Fixtures are saved under `/tmp/opencode/w405a-fixtures/` (never in the
//! repository) and served by an in-process loopback server.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::json;

use testkit::engine_resolve;
use testkit::replay::{
    aggregate_cell, diff_outputs, drive_run, fixture_dir_default, hidden_check,
    render_latency_table, render_request_table, Mode, RunSample, FIXTURES,
};

struct Config {
    engine: Option<String>,
    fixtures: PathBuf,
    runs: usize,
    port_base: u16,
    js_backend: Option<String>,
    timeout: Duration,
    poll: Duration,
    settle: Duration,
    json_out: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            engine: None,
            fixtures: fixture_dir_default(),
            runs: 5,
            port_base: 9620,
            js_backend: Some("jsc".to_string()),
            timeout: Duration::from_secs(30),
            poll: Duration::from_millis(2),
            settle: Duration::from_millis(250),
            json_out: Some("/tmp/opencode/w405a-replay.json".to_string()),
        }
    }
}

const USAGE: &str = "\
kyvelix-replay — W405A 3-mode local replay (A extraction / B extraction+no-visual / C full_compat)

  --engine PATH       kyvelix engine binary (default: resolved like other runners)
  --fixtures DIR      fixture root (default /tmp/opencode/w405a-fixtures)
  --runs N            fresh-engine runs per fixture×mode (default 5)
  --port-base P       first CDP port (default 9620)
  --js-backend KIND   engine --js-backend (default jsc; \"\" = engine default)
  --timeout-ms MS     navigation/extraction bound (default 30000)
  --poll-ms MS        extraction predicate poll (default 2)
  --settle-ms MS      post-TTE settle before output/request snapshot (default 250)
  --json PATH         JSON document (default /tmp/opencode/w405a-replay.json)
  -h, --help";

fn parse_args() -> Result<Config> {
    let mut cfg = Config::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let need = |a: &str, it: &mut std::iter::Skip<std::env::Args>| -> Result<String> {
            it.next().with_context(|| format!("{} needs a value", a))
        };
        match arg.as_str() {
            "--engine" => cfg.engine = Some(need("--engine", &mut args)?),
            "--fixtures" => cfg.fixtures = PathBuf::from(need("--fixtures", &mut args)?),
            "--runs" => {
                cfg.runs = need("--runs", &mut args)?
                    .parse()
                    .context("--runs must be a positive integer")?
            }
            "--port-base" => {
                cfg.port_base = need("--port-base", &mut args)?
                    .parse()
                    .context("--port-base must be a port")?
            }
            "--js-backend" => {
                let v = need("--js-backend", &mut args)?;
                cfg.js_backend = if v.is_empty() { None } else { Some(v) };
            }
            "--timeout-ms" => {
                cfg.timeout = Duration::from_millis(
                    need("--timeout-ms", &mut args)?
                        .parse()
                        .context("--timeout-ms must be an integer")?,
                )
            }
            "--poll-ms" => {
                cfg.poll = Duration::from_millis(
                    need("--poll-ms", &mut args)?
                        .parse()
                        .context("--poll-ms must be an integer")?,
                )
            }
            "--settle-ms" => {
                cfg.settle = Duration::from_millis(
                    need("--settle-ms", &mut args)?
                        .parse()
                        .context("--settle-ms must be an integer")?,
                )
            }
            "--json" => cfg.json_out = Some(need("--json", &mut args)?),
            "-h" | "--help" => {
                println!("{}", USAGE);
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument: {} (--help)", other),
        }
    }
    if cfg.runs == 0 {
        anyhow::bail!("--runs must be >= 1");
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
            Some(std::path::Path::new(engine_resolve::ENGINE_SOURCE_ROOT)),
            false,
        )?,
    };
    engine_resolve::announce(&resolution, "replay");
    Ok(resolution.path.clone())
}

fn relabel(diffs: Vec<String>, x: &str, y: &str) -> Vec<String> {
    diffs
        .into_iter()
        .map(|d| {
            // Single pass via placeholders so no substitution can rewrite the
            // output of an earlier one ("A-only" -> "B-only" -> ...).
            let s = d
                .replace("A-only", "\u{1}XO\u{1}")
                .replace("B-only", "\u{1}YO\u{1}")
                .replace("A=", "\u{1}XE\u{1}")
                .replace("B=", "\u{1}YE\u{1}");
            s.replace("\u{1}XO\u{1}", &format!("{}-only", x))
                .replace("\u{1}YO\u{1}", &format!("{}-only", y))
                .replace("\u{1}XE\u{1}", &format!("{}=", x))
                .replace("\u{1}YE\u{1}", &format!("{}=", y))
        })
        .collect()
}

async fn run(cfg: Config) -> Result<bool> {
    let binary = resolve_binary(&cfg)?;
    if !cfg.fixtures.join("static").is_dir() {
        anyhow::bail!(
            "fixtures root {} has no static/ fixture (expected /tmp/opencode/w405a-fixtures)",
            cfg.fixtures.display()
        );
    }
    println!(
        "[replay] W405A 3-mode local replay | engine {} | fixtures {} | runs {} | backend {}",
        binary,
        cfg.fixtures.display(),
        cfg.runs,
        cfg.js_backend.as_deref().unwrap_or("(engine default)")
    );
    println!(
        "[replay] A=extraction  B=extraction+block-visual(stylesheet/media/img/font)  C=full_compat (default)"
    );

    let mut all_runs: Vec<RunSample> = Vec::new();
    let mut cells = Vec::new();
    let mut diffs: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    let mut hidden: BTreeMap<String, BTreeMap<String, (bool, Vec<String>)>> = BTreeMap::new();
    let mut port = cfg.port_base;
    let mut failures = 0usize;

    for fixture in FIXTURES {
        let mut per_mode: BTreeMap<&'static str, Vec<RunSample>> = BTreeMap::new();
        for mode in Mode::ALL {
            for i in 1..=cfg.runs {
                let run = drive_run(
                    &binary,
                    &cfg.fixtures,
                    fixture,
                    mode,
                    i,
                    port,
                    cfg.js_backend.as_deref(),
                    cfg.timeout,
                    cfg.poll,
                    cfg.settle,
                )
                .await;
                port = cfg.port_base + (port - cfg.port_base + 1) % 400;
                match run {
                    Ok(sample) => {
                        println!(
                            "[replay] {:<6} {:<2} {:<20} run {}/{} | nav {:>7.1} | TTE {:>7.1} ms | CPU {:>7.1} | RSS {:>6.1} MB | PSS {:>6.1} MB | req {:>2} / {:>5} B | found {}",
                            fixture.key,
                            mode.key(),
                            mode.label(),
                            i,
                            cfg.runs,
                            sample.nav_ms,
                            sample.tte_ms,
                            sample.cpu_total_ms,
                            sample.rss_kb as f64 / 1024.0,
                            sample.pss_kb as f64 / 1024.0,
                            sample.requests.len(),
                            sample.byte_count(),
                            sample.extraction_found
                        );
                        if !sample.extraction_found {
                            failures += 1;
                        }
                        per_mode.entry(mode.key()).or_default().push(sample.clone());
                        all_runs.push(sample);
                    }
                    Err(e) => {
                        failures += 1;
                        eprintln!(
                            "[replay] {:<6} {:<2} run {}/{} FAILED: {:#}",
                            fixture.key,
                            mode.key(),
                            i,
                            cfg.runs,
                            e
                        );
                    }
                }
            }
        }
        for mode in Mode::ALL {
            if let Some(runs) = per_mode.get(mode.key()) {
                if runs.is_empty() {
                    continue;
                }
                cells.push(aggregate_cell(fixture.key, mode.key(), runs));
                let first = runs.iter().find(|r| !r.output.is_empty());
                let (ok, probs) = match first {
                    Some(r) => hidden_check(fixture.key, &r.output),
                    None => (false, vec!["no extraction output".to_string()]),
                };
                hidden
                    .entry(fixture.key.to_string())
                    .or_default()
                    .insert(mode.key().to_string(), (ok, probs));
            }
        }
        // Exact output diffs against the current production default (C).
        let out_a = per_mode
            .get("A")
            .and_then(|r| r.iter().find(|x| !x.output.is_empty()))
            .map(|r| r.output.clone());
        let out_b = per_mode
            .get("B")
            .and_then(|r| r.iter().find(|x| !x.output.is_empty()))
            .map(|r| r.output.clone());
        let out_c = per_mode
            .get("C")
            .and_then(|r| r.iter().find(|x| !x.output.is_empty()))
            .map(|r| r.output.clone());
        let mut fd: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if let (Some(a), Some(c)) = (&out_a, &out_c) {
            fd.insert("A_vs_C".into(), relabel(diff_outputs(a, c), "A", "C"));
        }
        if let (Some(b), Some(c)) = (&out_b, &out_c) {
            fd.insert("B_vs_C".into(), relabel(diff_outputs(b, c), "B", "C"));
        }
        if let (Some(a), Some(b)) = (&out_a, &out_b) {
            fd.insert("A_vs_B".into(), relabel(diff_outputs(a, b), "A", "B"));
        }
        diffs.insert(fixture.key.to_string(), fd);

        println!();
        println!("===== {} =====", fixture.key);
        for mode in Mode::ALL {
            if let Some((ok, probs)) = hidden.get(fixture.key).and_then(|m| m.get(mode.key())) {
                println!(
                    "[replay] {} {} hidden-check: {} {}",
                    fixture.key,
                    mode.key(),
                    if *ok { "PASS" } else { "FAIL" },
                    probs.join("; ")
                );
            }
        }
        if let Some(fd) = diffs.get(fixture.key) {
            for (k, v) in fd {
                println!(
                    "[replay] {} {} exact-output-diff: {}",
                    fixture.key,
                    k,
                    if v.is_empty() {
                        "IDENTICAL".to_string()
                    } else {
                        v.join(" | ")
                    }
                );
            }
        }
    }

    println!();
    println!("===== REQUESTS / BYTES (fixture × mode) =====");
    print!("{}", render_request_table(&cells));
    println!();
    println!("===== TTE / CPU / RSS / PSS (fixture × mode) =====");
    print!("{}", render_latency_table(&cells));

    // Mode B leak audit: visual resource wire requests must be zero.
    let mut b_leaks: Vec<String> = Vec::new();
    for c in cells.iter().filter(|c| c.mode == "B") {
        let vis: u64 = c
            .type_count_med
            .iter()
            .filter(|(t, _)| matches!(t.as_str(), "Stylesheet" | "Image" | "Font" | "Media"))
            .map(|(_, v)| *v as u64)
            .sum();
        if vis > 0 {
            b_leaks.push(format!("{}: {} visual request(s)", c.fixture, vis));
        }
    }
    println!();
    println!(
        "[replay] mode-B visual-wire audit: {}",
        if b_leaks.is_empty() {
            "PASS (0 stylesheet/image/font/media requests)".to_string()
        } else {
            format!("FAIL — {}", b_leaks.join("; "))
        }
    );

    if let Some(path) = &cfg.json_out {
        let doc = json!({
            "wave": "W405A",
            "engine": binary,
            "fixtures": cfg.fixtures.to_string_lossy(),
            "runs_per_cell": cfg.runs,
            "js_backend": cfg.js_backend,
            "cells": cells,
            "runs": all_runs,
            "exact_output_diffs": diffs,
            "hidden_checks": hidden.iter().map(|(f, m)| {
                (f.clone(), m.iter().map(|(k, (ok, p))| (k.clone(), json!({"ok": ok, "problems": p}))).collect::<BTreeMap<_, _>>())
            }).collect::<BTreeMap<_, _>>(),
            "mode_b_visual_leaks": b_leaks,
            "failures": failures,
        });
        std::fs::write(path, serde_json::to_string_pretty(&doc)?)
            .with_context(|| format!("writing JSON to {}", path))?;
        println!("[replay] json: {}", path);
    }

    let extracted = all_runs.iter().filter(|r| r.extraction_found).count();
    println!(
        "[replay] {} run(s), {} extracted, {} not-extracted, {} failed | verdict {}",
        all_runs.len(),
        extracted,
        all_runs.len() - extracted,
        failures,
        if failures == 0 && extracted == all_runs.len() && all_runs.len() > 0 {
            "PASS"
        } else {
            "FAIL"
        }
    );
    Ok(failures == 0 && extracted == all_runs.len() && !all_runs.is_empty())
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[replay] argument error: {}\n{}", e, USAGE);
            std::process::exit(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[replay] failed to build tokio runtime: {}", e);
            std::process::exit(2);
        }
    };
    match runtime.block_on(run(cfg)) {
        Ok(ok) => std::process::exit(if ok { 0 } else { 1 }),
        Err(e) => {
            eprintln!("[replay] ERROR: {:#}", e);
            std::process::exit(2);
        }
    }
}