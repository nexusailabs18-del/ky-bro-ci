//! kyvelix-async-ready — KYVELIX-W453A deterministic async readiness harness.
//!
//! Serves the W453A async fixtures over loopback and measures, per fixture,
//! the OLD extraction predicate (`scrape::extraction_expr_for` +
//! `wait_for_extraction`) against the NEW readiness contract
//! (`async_ready::wait_for_ready`: visible-text predicate + timer/task/DOM
//! quiescence, bounded grace). Each cell is a fresh engine process.
//!
//! Usage:
//!   kyvelix-async-ready [--engine PATH] [--js-backend quickjs|jsc]
//!                       [--full] [--timeout-ms 3000] [--port 9595]
//!                       [--only name[,name...]] [--json PATH]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use testkit::async_ready::{
    fixture_by_name, wait_for_ready_cached, wait_for_ready_js, ReadinessContract, ASYNC_FIXTURES,
    FRAME_HTML, SLOW_SCRIPT_JS,
};
use testkit::harness::{spawn_engine, CdpClient};
use testkit::scrape::{extraction_expr_for, wait_for_extraction};

const DEFAULT_PORT: u16 = 9595;

struct Server {
    port: u16,
    stop: Arc<AtomicBool>,
}

impl Server {
    fn start() -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).context("bind fixture server")?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = stop.clone();
        std::thread::spawn(move || {
            while !stop_t.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        std::thread::spawn(move || {
                            let _ = handle(stream);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self { port, stop })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn handle(mut stream: TcpStream) -> std::io::Result<()> {
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf)?;
    let req = String::from_utf8_lossy(&buf[..n]);
    let path = req
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/");
    let path = path.split('?').next().unwrap_or(path);
    let (status, ctype, body): (&str, &str, Vec<u8>) = match path {
        "/data.txt" => ("200 OK", "text/plain", b"ASYNC-MARKER-42".to_vec()),
        "/slowdata.txt" => {
            std::thread::sleep(Duration::from_millis(300));
            ("200 OK", "text/plain", b"ASYNC-MARKER-42".to_vec())
        }
        "/slow.js" => {
            std::thread::sleep(Duration::from_millis(200));
            ("200 OK", "application/javascript", SLOW_SCRIPT_JS.as_bytes().to_vec())
        }
        "/frame.html" => ("200 OK", "text/html", FRAME_HTML.as_bytes().to_vec()),
        "/hang" => {
            // Never respond; hold the socket until the harness kills the
            // engine (bounded by the caller's timeout).
            std::thread::sleep(Duration::from_secs(8));
            return Ok(());
        }
        other => {
            let key = other.trim_start_matches('/').trim_end_matches(".html");
            match fixture_by_name(key) {
                Some(f) => ("200 OK", "text/html", f.html.as_bytes().to_vec()),
                None => ("404 Not Found", "text/plain", b"not found".to_vec()),
            }
        }
    };
    let head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        status,
        ctype,
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&body)?;
    stream.flush()
}

struct Config {
    engine: Option<String>,
    js_backend: String,
    full: bool,
    native_ready: bool,
    timeout: Duration,
    port: u16,
    only: Vec<String>,
    json: Option<String>,
}

fn parse_args() -> Result<Config> {
    let mut cfg = Config {
        engine: None,
        js_backend: "quickjs".to_string(),
        full: false,
        native_ready: true,
        timeout: Duration::from_millis(3000),
        port: DEFAULT_PORT,
        only: Vec::new(),
        json: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--engine" => cfg.engine = Some(args.next().context("--engine needs a path")?),
            "--js-backend" => cfg.js_backend = args.next().context("--js-backend needs a value")?,
            "--full" => cfg.full = true,
            "--no-native-ready" => cfg.native_ready = false,
            "--timeout-ms" => {
                cfg.timeout = Duration::from_millis(
                    args.next()
                        .context("--timeout-ms needs a value")?
                        .parse::<u64>()
                        .context("--timeout-ms must be an integer")?,
                );
            }
            "--port" => {
                cfg.port = args
                    .next()
                    .context("--port needs a value")?
                    .parse::<u16>()
                    .context("--port must be a port")?;
            }
            "--only" => {
                cfg.only = args
                    .next()
                    .context("--only needs a comma list")?
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            "--json" => cfg.json = Some(args.next().context("--json needs a path")?),
            "-h" | "--help" => {
                println!("kyvelix-async-ready [--engine PATH] [--js-backend KIND] [--full] [--timeout-ms MS] [--port P] [--only a,b] [--json PATH]");
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument: {}", other),
        }
    }
    Ok(cfg)
}

fn resolve_engine(cfg: &Config) -> Result<String> {
    if let Some(e) = &cfg.engine {
        return Ok(e.clone());
    }
    let r = testkit::engine_resolve::resolve_engine_binary(
        testkit::engine_resolve::engine_env_pin().as_deref(),
        &testkit::engine_resolve::engine_candidate_paths(),
        Some(std::path::Path::new(testkit::engine_resolve::ENGINE_SOURCE_ROOT)),
        false,
    )?;
    Ok(r.path)
}

struct Cell {
    fixture: String,
    mode: &'static str,
    found: bool,
    quiescent: bool,
    tte_ms: f64,
    checks: u32,
    final_out: String,
    final_has: bool,
    /// Body-only visible text contained the marker at the TTE instant
    /// (title excluded, script/style excluded, shadow/iframe included).
    body_at_tte: bool,
    /// KYVELIX-W469A: readiness satisfied by the native fast path.
    native_path: bool,
}

async fn run_cell(
    binary: &str,
    cfg: &Config,
    server_port: u16,
    fixture: &str,
    mode: &'static str,
) -> Result<Cell> {
    let extra: Vec<&str> = vec!["--js-backend", &cfg.js_backend];
    let envs: Vec<(&str, &str)> = if cfg.full {
        Vec::new()
    } else {
        vec![("KYVELIX_EXTRACTION_MODE", "1")]
    };
    let unset: Vec<&str> = if cfg.full {
        vec!["KYVELIX_EXTRACTION_MODE"]
    } else {
        Vec::new()
    };
    let mut proc = testkit::harness::EngineProcess::spawn_with_env(
        binary, cfg.port, &extra, &envs, &unset,
    )?;
    let ws_url = proc.ws_url.clone();
    let url = format!("http://127.0.0.1:{}/{}.html", server_port, fixture);
    let result = async {
        let mut cdp = CdpClient::connect(&ws_url).await?;
        for m in ["Runtime.enable", "Page.enable", "Log.enable"] {
            cdp.call(m, json!({}), None).await?;
        }
        let target: String = cdp
            .call("Target.createTarget", json!({"url":"about:blank"}), None)
            .await?
            .get("targetId")
            .and_then(|v| v.as_str())
            .context("no targetId")?
            .to_string();
        let session: String = cdp
            .call(
                "Target.attachToTarget",
                json!({"targetId": target, "flatten": true}),
                None,
            )
            .await?
            .get("sessionId")
            .and_then(|v| v.as_str())
            .context("no sessionId")?
            .to_string();
        cdp.call("Runtime.enable", json!({}), Some(&session)).await?;
        cdp.call("Page.enable", json!({}), Some(&session)).await?;
        let nav_send = Instant::now();
        let nav = cdp
            .call_collecting_events(
                "Page.navigate",
                json!({"url": url}),
                Some(&session),
                cfg.timeout,
                &["Page.loadEventFired"],
            )
            .await?;
        if let Some(err) = nav.response.get("errorText") {
            anyhow::bail!("navigate error: {}", err);
        }
        let mut native_path = false;
        let (found, quiescent, tte_ms, checks) = if mode == "old" {
            let expr = extraction_expr_for(testkit::async_ready::ASYNC_MARKER);
            let out = wait_for_extraction(
                &mut cdp,
                &session,
                &expr,
                nav_send,
                cfg.timeout,
                Duration::from_millis(2),
            )
            .await;
            (out.found, false, out.ready_ms, out.checks)
        } else {
            let contract = ReadinessContract {
                timeout: cfg.timeout,
                ..ReadinessContract::default()
            };
            // KYVELIX-W469A: default = native readiness first (script-free
            // pages), W453A JS contract fallback for script pages.
            let out = if cfg.native_ready {
                let r = wait_for_ready_cached(
                    &mut cdp,
                    &session,
                    testkit::async_ready::ASYNC_MARKER,
                    nav_send,
                    &contract,
                )
                .await;
                native_path = r.native_path;
                r.outcome
            } else {
                wait_for_ready_js(
                    &mut cdp,
                    &session,
                    testkit::async_ready::ASYNC_MARKER,
                    nav_send,
                    &contract,
                )
                .await
            };
            (out.found, out.quiescent, out.ready_ms, out.checks)
        };
        // Body-only visible text at the TTE instant (before any settle):
        // detects an early/partial extraction (script-source or title trap).
        let body_expr = testkit::async_ready::visible_text_predicate_expr(
            testkit::async_ready::ASYNC_MARKER,
            &ReadinessContract {
                include_title: false,
                ..ReadinessContract::default()
            },
        );
        let body_eval = cdp
            .call(
                "Runtime.evaluate",
                json!({"expression": body_expr, "returnByValue": true}),
                Some(&session),
            )
            .await?;
        let body_at_tte = body_eval
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        // Let any late work settle, then read the rendered #out text.
        tokio::time::sleep(Duration::from_millis(350)).await;
        let eval = cdp
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": "JSON.stringify({out: (document.getElementById('out')||{}).textContent||'', body: (document.body&&document.body.textContent)||''})",
                    "returnByValue": true
                }),
                Some(&session),
            )
            .await?;
        let raw = eval
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(|v| v.as_str())
            .unwrap_or("{}");
        let v: Value = serde_json::from_str(raw).unwrap_or(json!({}));
        let final_out = v.get("out").and_then(|x| x.as_str()).unwrap_or("").to_string();
        // Final correctness check uses the same visible-text walk (includes
        // open shadow roots and same-origin iframes, excludes script/style).
        let vis_expr = testkit::async_ready::visible_text_predicate_expr(
            testkit::async_ready::ASYNC_MARKER,
            &ReadinessContract::default(),
        );
        let vis = cdp
            .call(
                "Runtime.evaluate",
                json!({"expression": vis_expr, "returnByValue": true}),
                Some(&session),
            )
            .await?;
        let final_has = vis
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        Ok::<Cell, anyhow::Error>(Cell {
            fixture: fixture.to_string(),
            mode,
            found,
            quiescent,
            tte_ms,
            checks,
            final_out,
            final_has,
            body_at_tte,
            native_path,
        })
    }
    .await;
    proc.kill();
    result
}

async fn run(cfg: Config) -> Result<()> {
    let binary = resolve_engine(&cfg)?;
    let server = Server::start()?;
    println!(
        "[async-ready] engine {} | backend {} | mode {} | timeout {} ms | fixtures {}",
        binary,
        cfg.js_backend,
        if cfg.full { "full_compat" } else { "extraction" },
        cfg.timeout.as_millis(),
        ASYNC_FIXTURES.len()
    );
    let mut cells: Vec<Cell> = Vec::new();
    for f in ASYNC_FIXTURES {
        if !cfg.only.is_empty() && !cfg.only.iter().any(|n| n == f.name) {
            continue;
        }
        for mode in ["old", "new"] {
            match run_cell(&binary, &cfg, server.port, f.name, mode).await {
                Ok(c) => {
                    println!(
                        "[async-ready] {:<20} {:<3} found={:<5} quiescent={:<5} tte={:>7.1} ms checks={:<4} path={:<6} body@tte={:<5} final_has={:<5} out={:?}",
                        c.fixture, c.mode, c.found, c.quiescent, c.tte_ms, c.checks,
                        if c.native_path { "native" } else { "js" }, c.body_at_tte, c.final_has, c.final_out
                    );
                    cells.push(c);
                }
                Err(e) => {
                    eprintln!("[async-ready] {:<20} {:<3} ERROR: {:#}", f.name, mode, e);
                }
            }
        }
    }
    // Summary: old early/partial vs new early/partial/hang.
    let mut old_early = 0;
    let mut new_early = 0;
    let mut old_hang = 0;
    let mut new_hang = 0;
    for f in ASYNC_FIXTURES {
        let old = cells.iter().find(|c| c.fixture == f.name && c.mode == "old");
        let new = cells.iter().find(|c| c.fixture == f.name && c.mode == "new");
        if let Some(o) = old {
            if o.found && !o.body_at_tte {
                old_early += 1;
            }
            if !o.found {
                old_hang += 1;
            }
        }
        if let Some(n) = new {
            if n.found && !n.body_at_tte {
                new_early += 1;
            }
            if !n.found {
                new_hang += 1;
            }
        }
    }
    println!(
        "[async-ready] SUMMARY old: early/partial={} hang={} | new: early/partial={} hang={}",
        old_early, old_hang, new_early, new_hang
    );
    if let Some(path) = &cfg.json {
        let doc = json!({
            "engine": binary,
            "backend": cfg.js_backend,
            "mode": if cfg.full { "full_compat" } else { "extraction" },
            "timeout_ms": cfg.timeout.as_millis(),
            "cells": cells.iter().map(|c| json!({
                "fixture": c.fixture, "mode": c.mode, "found": c.found,
                "quiescent": c.quiescent, "tte_ms": c.tte_ms, "checks": c.checks,
                "final_out": c.final_out, "final_has": c.final_has, "body_at_tte": c.body_at_tte,
                "native_path": c.native_path,
            })).collect::<Vec<_>>(),
            "summary": {"old_early": old_early, "old_hang": old_hang, "new_early": new_early, "new_hang": new_hang},
        });
        std::fs::write(path, serde_json::to_string_pretty(&doc)?)?;
        println!("json: {}", path);
    }
    Ok(())
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[async-ready] argument error: {:#}", e);
            std::process::exit(2);
        }
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    match rt.block_on(run(cfg)) {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            eprintln!("[async-ready] ERROR: {:#}", e);
            std::process::exit(2);
        }
    }
}
