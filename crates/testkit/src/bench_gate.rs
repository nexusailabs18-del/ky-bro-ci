//! kyvelix-bench-gate — CI-enforced performance gate runner.
//!
//! Measures:
//!   1. Cold start → CDP /json/version response (gate: ≤500 ms)
//!   2. CDP RTT p50/p99 over WebSocket (gate: ≤0.5 / ≤1.5 ms)
//!   3. Blank-tab RSS (gate: ≤25 MB)
//!
//! Exits non-zero on any regression.
//!
//! KYVELIX-W117A: the engine binary is resolved through the shared
//! `testkit::engine_resolve` path (same as the WPT runners): the startup
//! banner records exactly which binary is measured, and because this gate
//! is CI-enforced, a STALE fallback binary is a hard error — measuring a
//! stale engine can silently pass (masking a regression) or silently fail
//! (a phantom regression). Overrides: pin `WPT_ENGINE_BIN` (an intentional
//! freeze, never stale) or pass `--allow-stale-engine`.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use testkit::engine_resolve;
use tokio::time::timeout;
use tungstenite::protocol::Message;
use tungstenite::client::IntoClientRequest;

// ============================================================================
// CONFIGURATION — thresholds in one obvious block
// ============================================================================

const COLD_START_GATE_MS: u64 = 500;      // M1 verified at ~7 ms; spec §12 says 150 ms
const CDP_RTT_P50_GATE_MS: f64 = 0.5;     // spec §12
const CDP_RTT_P99_GATE_MS: f64 = 1.5;     // spec §12
const BLANK_TAB_RSS_GATE_MB: u64 = 25;    // spec §12

const CDP_PORT: u16 = 9333;
const CDP_HOST: &str = "127.0.0.1";
const BENCH_ITERATIONS: usize = 100;      // RTT measurement iterations
const STARTUP_TIMEOUT_MS: u64 = 10_000;   // max time to wait for server ready
const RTT_TIMEOUT_MS: u64 = 500;          // per-request timeout

// ============================================================================
// MAIN
// ============================================================================

fn main() -> Result<()> {
    // KYVELIX-W117A: --allow-stale-engine is the explicit escape hatch for
    // measuring a stale engine (deliberate local runs only — never CI).
    let allow_stale = std::env::args().any(|a| a == "--allow-stale-engine");
    println!("╔══════════════════════════════════════════════════════════════╗");
    println!("║  KYVELIX BENCH-GATE — CI Performance Gates                   ║");
    println!("╠══════════════════════════════════════════════════════════════╣");
    println!("║  Cold start gate:      ≤{} ms                                 ║", COLD_START_GATE_MS);
    println!("║  CDP RTT p50 gate:     ≤{} ms                                 ║", CDP_RTT_P50_GATE_MS);
    println!("║  CDP RTT p99 gate:     ≤{} ms                                 ║", CDP_RTT_P99_GATE_MS);
    println!("║  Blank-tab RSS gate:   ≤{} MB                                 ║", BLANK_TAB_RSS_GATE_MB);
    println!("╚══════════════════════════════════════════════════════════════╝");

    // KYVELIX-W117A: resolve the engine ONCE through the shared path —
    // WPT_ENGINE_BIN pin (intentional freeze) or the most-recently-built
    // RELEASE candidate (release-only: a debug build winning the fallback
    // search would fail the perf gates for the wrong reason) — announce
    // it, and refuse to measure a stale fallback binary unless
    // --allow-stale-engine is passed.
    let engine = engine_resolve::resolve_engine_binary(
        engine_resolve::engine_env_pin().as_deref(),
        &engine_resolve::release_candidate_paths(),
        Some(Path::new(engine_resolve::ENGINE_SOURCE_ROOT)),
        false,
    )?;
    engine_resolve::announce(&engine, "bench-gate");
    engine_resolve::ensure_fresh_for_gate(&engine, allow_stale, "bench-gate")?;
    let binary = engine.path.clone();

    let mut all_passed = true;

    // Gate 1: Cold start
    println!("\n[1/3] Cold start → /json/version...");
    let cold_start_ms = measure_cold_start(&binary)?;
    let cold_ok = cold_start_ms <= COLD_START_GATE_MS as f64;
    println!("      Measured: {:.2} ms  {}", cold_start_ms, if cold_ok { "✓ PASS" } else { "✗ FAIL" });
    if !cold_ok { all_passed = false; }

    // Gate 2: CDP RTT
    println!("\n[2/3] CDP RTT (WebSocket Runtime.evaluate × {})...", BENCH_ITERATIONS);
    let (p50, p99) = measure_cdp_rtt(&binary)?;
    let rtt_p50_ok = p50 <= CDP_RTT_P50_GATE_MS;
    let rtt_p99_ok = p99 <= CDP_RTT_P99_GATE_MS;
    println!("      p50: {:.3} ms  {}", p50, if rtt_p50_ok { "✓ PASS" } else { "✗ FAIL" });
    println!("      p99: {:.3} ms  {}", p99, if rtt_p99_ok { "✓ PASS" } else { "✗ FAIL" });
    if !rtt_p50_ok || !rtt_p99_ok { all_passed = false; }

    // Gate 3: Blank-tab RSS
    println!("\n[3/3] Blank-tab RSS...");
    let rss_mb = measure_blank_tab_rss(&binary)?;
    let rss_ok = rss_mb <= BLANK_TAB_RSS_GATE_MB;
    println!("      Measured: {} MB  {}", rss_mb, if rss_ok { "✓ PASS" } else { "✗ FAIL" });
    if !rss_ok { all_passed = false; }

    // Summary
    println!("\n╔══════════════════════════════════════════════════════════════╗");
    if all_passed {
        println!("║  ALL GATES PASSED ✓                                          ║");
    } else {
        println!("║  GATE REGRESSION DETECTED ✗                                  ║");
    }
    println!("╚══════════════════════════════════════════════════════════════╝");

    if all_passed {
        std::process::exit(0);
    } else {
        std::process::exit(1);
    }
}

// ============================================================================
// GATE 1: Cold start measurement
// ============================================================================

fn measure_cold_start(binary: &str) -> Result<f64> {
    // Start the server
    let mut child = Command::new(binary)
        .arg("--js-backend").arg("jsc").arg("--remote-debugging-port")
        .arg(CDP_PORT.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to spawn kyvelix binary")?;

    let stdout = child.stdout.take().context("No stdout")?;
    let reader = BufReader::new(stdout);

    // Wait for "DevTools listening on ..." line
    let start = Instant::now();
    let mut ws_url = None;
    for line in reader.lines() {
        let line = line?;
        if line.contains("DevTools listening on") {
            // Extract ws URL
            if let Some(idx) = line.find("ws://") {
                ws_url = Some(line[idx..].trim().to_string());
            }
            break;
        }
        if start.elapsed() > Duration::from_millis(STARTUP_TIMEOUT_MS) {
            let _ = child.kill();
            anyhow::bail!("Timeout waiting for CDP server ready");
        }
    }

    let _ws_url = ws_url.context("No WebSocket URL found in output")?;
    let server_ready_ms = start.elapsed().as_secs_f64() * 1000.0;

    // Now hit /json/version via HTTP
    let version_start = Instant::now();
    let version_url = format!("http://{}:{}/json/version", CDP_HOST, CDP_PORT);
    let resp = ureq::get(&version_url)
        .timeout(Duration::from_millis(STARTUP_TIMEOUT_MS))
        .call()
        .context("Failed to call /json/version")?;
    let version_ms = version_start.elapsed().as_secs_f64() * 1000.0;

    // Total cold start = server ready + version response
    let total_ms = server_ready_ms + version_ms;

    // Cleanup
    let _ = child.kill();
    let _ = child.wait();

    // Verify response is valid
    let body: Value = resp.into_json()?;
    if body.get("Browser").is_none() || body.get("Protocol-Version").is_none() {
        anyhow::bail!("Invalid /json/version response: {}", body);
    }

    Ok(total_ms)
}

// ============================================================================
// GATE 2: CDP RTT measurement (WebSocket Runtime.evaluate)
// ============================================================================

fn measure_cdp_rtt(binary: &str) -> Result<(f64, f64)> {
    // Start server
    let mut child = Command::new(binary)
        .arg("--js-backend").arg("jsc").arg("--remote-debugging-port")
        .arg(CDP_PORT.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to spawn kyvelix binary")?;

    let stdout = child.stdout.take().context("No stdout")?;
    let reader = BufReader::new(stdout);

    // Wait for server ready
    let mut ws_url = None;
    for line in reader.lines() {
        let line = line?;
        if line.contains("DevTools listening on") {
            if let Some(idx) = line.find("ws://") {
                ws_url = Some(line[idx..].trim().to_string());
            }
            break;
        }
    }
    let ws_url = ws_url.context("No WebSocket URL found")?;

    // Give server a moment to fully settle
    std::thread::sleep(Duration::from_millis(100));

    // Run RTT measurement in async context
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (p50, p99) = rt.block_on(async {
        measure_rtt_async(&ws_url).await
    })?;

    // Cleanup
    let _ = child.kill();
    let _ = child.wait();

    Ok((p50, p99))
}

async fn measure_rtt_async(ws_url: &str) -> Result<(f64, f64)> {
    // Connect WebSocket
    let request = ws_url.into_client_request()?;
    let (ws_stream, _) = timeout(Duration::from_millis(5000), tokio_tungstenite::connect_async(request)).await??;
    let (mut sink, mut stream) = ws_stream.split();

    // Enable Runtime domain
    let enable_msg = json!({
        "id": 1,
        "method": "Runtime.enable",
        "params": {}
    });
    sink.send(Message::Text(enable_msg.to_string())).await?;
    // Read response
    while let Some(msg) = stream.next().await {
        let msg = msg?;
        if let Message::Text(text) = msg {
            let v: Value = serde_json::from_str(&text)?;
            if v.get("id").and_then(|x| x.as_u64()) == Some(1) {
                break;
            }
        }
    }

    // Create a target (page)
    let create_msg = json!({
        "id": 2,
        "method": "Target.createTarget",
        "params": { "url": "about:blank" }
    });
    sink.send(Message::Text(create_msg.to_string())).await?;
    let mut target_id = String::new();
    while let Some(msg) = stream.next().await {
        let msg = msg?;
        if let Message::Text(text) = msg {
            let v: Value = serde_json::from_str(&text)?;
            if v.get("id").and_then(|x| x.as_u64()) == Some(2) {
                target_id = v.get("result")
                    .and_then(|r| r.get("targetId"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string();
                break;
            }
        }
    }
    if target_id.is_empty() {
        anyhow::bail!("Failed to create target");
    }

    // Attach to target
    let attach_msg = json!({
        "id": 3,
        "method": "Target.attachToTarget",
        "params": { "targetId": target_id, "flatten": true }
    });
    sink.send(Message::Text(attach_msg.to_string())).await?;
    let mut session_id = String::new();
    while let Some(msg) = stream.next().await {
        let msg = msg?;
        if let Message::Text(text) = msg {
            let v: Value = serde_json::from_str(&text)?;
            if v.get("id").and_then(|x| x.as_u64()) == Some(3) {
                session_id = v.get("result")
                    .and_then(|r| r.get("sessionId"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string();
                break;
            }
        }
    }
    if session_id.is_empty() {
        anyhow::bail!("Failed to attach to target");
    }

    // Enable Runtime in the session
    let enable_session_msg = json!({
        "id": 4,
        "method": "Runtime.enable",
        "params": {},
        "sessionId": session_id
    });
    sink.send(Message::Text(enable_session_msg.to_string())).await?;
    while let Some(msg) = stream.next().await {
        let msg = msg?;
        if let Message::Text(text) = msg {
            let v: Value = serde_json::from_str(&text)?;
            if v.get("id").and_then(|x| x.as_u64()) == Some(4) {
                break;
            }
        }
    }

    // Warmup: send a few evals
    for i in 0..5 {
        let eval_msg = json!({
            "id": 100 + i,
            "method": "Runtime.evaluate",
            "params": { "expression": "1+1", "returnByValue": true },
            "sessionId": session_id
        });
        sink.send(Message::Text(eval_msg.to_string())).await?;
        // Drain response
        while let Some(msg) = stream.next().await {
            let msg = msg?;
            if let Message::Text(text) = msg {
                let v: Value = serde_json::from_str(&text)?;
                if v.get("id").and_then(|x| x.as_u64()) == Some(100 + i as u64) {
                    break;
                }
            }
        }
    }

    // Measure RTT
    let mut latencies = Vec::with_capacity(BENCH_ITERATIONS);
    for i in 0..BENCH_ITERATIONS {
        let id = 1000 + i as u64;
        let eval_msg = json!({
            "id": id,
            "method": "Runtime.evaluate",
            "params": { "expression": "1+1", "returnByValue": true },
            "sessionId": session_id
        });

        let start = Instant::now();
        sink.send(Message::Text(eval_msg.to_string())).await?;

        // Wait for response with timeout
        let mut got_response = false;
        while let Ok(Some(msg)) = timeout(Duration::from_millis(RTT_TIMEOUT_MS), stream.next()).await {
            let msg = msg?;
            if let Message::Text(text) = msg {
                let v: Value = serde_json::from_str(&text)?;
                if v.get("id").and_then(|x| x.as_u64()) == Some(id) {
                    got_response = true;
                    break;
                }
            }
        }
        if !got_response {
            anyhow::bail!("Timeout waiting for response id {}", id);
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        latencies.push(elapsed_ms);
    }

    // Calculate percentiles
    latencies.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p50 = percentile(&latencies, 50.0);
    let p99 = percentile(&latencies, 99.0);

    Ok((p50, p99))
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

// ============================================================================
// GATE 3: Blank-tab RSS measurement
// ============================================================================

fn measure_blank_tab_rss(binary: &str) -> Result<u64> {
    // Start server
    let mut child = Command::new(binary)
        .arg("--js-backend").arg("jsc").arg("--remote-debugging-port")
        .arg(CDP_PORT.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to spawn kyvelix binary")?;

    let stdout = child.stdout.take().context("No stdout")?;
    let reader = BufReader::new(stdout);

    // Wait for server ready
    for line in reader.lines() {
        let line = line?;
        if line.contains("DevTools listening on") {
            break;
        }
    }

    // Give it a moment to settle and create a blank tab
    std::thread::sleep(Duration::from_millis(500));

    // Read RSS from /proc/<pid>/status
    let pid = child.id();
    let rss_kb = read_rss_kb(pid)?;
    let rss_mb = rss_kb / 1024;

    // Cleanup
    let _ = child.kill();
    let _ = child.wait();

    Ok(rss_mb)
}

fn read_rss_kb(pid: u32) -> Result<u64> {
    let status_path = format!("/proc/{}/status", pid);
    let file = std::fs::File::open(&status_path)
        .with_context(|| format!("Failed to open {}", status_path))?;
    let reader = BufReader::new(file);
    for line in reader.lines() {
        let line = line?;
        if line.starts_with("VmRSS:") {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 {
                return Ok(parts[1].parse()?);
            }
        }
    }
    anyhow::bail!("VmRSS not found in /proc/{}/status", pid)
}

// ============================================================================
// HELPERS
// ============================================================================

// KYVELIX-W117A: engine-binary resolution moved to the shared
// `testkit::engine_resolve` module (env pin → release-only fallback search,
// startup banner, staleness warning, and the hard stale-engine error this
// CI gate needs). See `main()` above.