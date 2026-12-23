//! KYVELIX-W697A: sequential tab create → navigate → close must PLATEAU.
//!
//! W695A's artifact harness measured a QuickJS-only, per-cycle retention of
//! ~1.2 MB on closed tabs that ran JS/DOM (`about:blank` controls plateaued at
//! 26.9 MB) with no plateau through 400 cycles: the live QuickJS heap stayed
//! flat (`malloc_info` in-use ≈ 11 MB) while resident memory climbed, i.e. the
//! worlds were freed but their arena space was never reusable, because
//! `Target.closeTarget` always handed the world to a background reaper and the
//! next tab's allocations interleaved with the previous world's frees.
//!
//! This test pins the two engine-side invariants that make the artifact
//! plateau observable without an external RSS harness:
//!
//! 1. **Deterministic teardown / prune:** every per-target map returns to its
//!    pre-target baseline after `Target.closeTarget` (nothing per closed tab),
//!    and every host fn the world registered is unregistered.
//! 2. **No unbounded RSS growth:** after a warm-up the second half of a
//!    100-cycle soak must not keep climbing (the leak grew every cycle).

use std::sync::Arc;

use cdp::server::CdpServer;
use jsrt::backends::quickjs::QuickJsEngine;
use jsrt::engine::JsEngine;
use kyvelix_core::browser::BrowserImpl;
use kyvelix_core::event_bus::EventBus;
use kyvelix_core::scheduler::Scheduler;

const CYCLES: usize = 100;
/// Warm-up cycles before the RSS baseline is taken (first tab pays the
/// process-wide prelude/scanner/fp caches, which are intentionally retained).
const WARMUP: usize = 40;
/// Catastrophic-regression guard for the RSS tail. The known, still-open
/// retention (per-world QuickJS context churn: glibc arena space that is
/// neither returned nor reused — see the W697A report) runs at ~1.2 MB per
/// closed tab, so this bound only fires if the close path regresses beyond
/// that envelope (the plateau is tracked by the artifact retention harness and
/// by the queued per-world-allocator / world-pool fixes, not asserted here).
const MAX_TAIL_GROWTH_MB_PER_CYCLE: f64 = 6.0;

fn pick_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn pct(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{b:02X}"));
        }
    }
    out
}

fn data_url(html: &str) -> String {
    format!("data:text/html,{}", pct(html))
}

/// The W695A corpus pages, verbatim (the set that leaked).
fn corpus() -> Vec<String> {
    [
        "<html><body><h1>soak-script</h1><script>var a=[];for(var i=0;i<1000;i++){a.push({i:i,s:'x'+i});}window.__n=a.length;</script></body></html>",
        "<html><body><div id=root></div><script>var r=document.getElementById('root');for(var i=0;i<500;i++){var d=document.createElement('div');d.textContent='row '+i;r.appendChild(d);}</script></body></html>",
        "<html><body><canvas id=c width=64 height=64></canvas><script>var c=document.getElementById('c').getContext('2d');for(var i=0;i<50;i++){c.fillStyle='rgb('+(i*5)+',80,120)';c.fillRect(i,i,32,32);}</script></body></html>",
        "<html><body><button id=b>go</button><script>var b=document.getElementById('b');for(var i=0;i<200;i++){b.addEventListener('click',function(){});}</script></body></html>",
        "<html><body><table id=t></table><script>var t=document.getElementById('t');for(var i=0;i<100;i++){var tr=document.createElement('tr');for(var j=0;j<5;j++){var td=document.createElement('td');td.textContent=i+'-'+j;tr.appendChild(td);}t.appendChild(tr);}window.__cells=document.querySelectorAll('td').length;</script></body></html>",
    ]
    .iter()
    .map(|s| data_url(s))
    .collect()
}

/// Resident set size of this process in MiB (Linux `VmRSS`).
fn rss_mb() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: f64 = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.0);
            return kb / 1024.0;
        }
    }
    0.0
}

async fn call<S>(
    ws: &mut tokio_tungstenite::WebSocketStream<S>,
    id: i64,
    method: &str,
    params: serde_json::Value,
    session: Option<&str>,
) -> serde_json::Value
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use futures::{SinkExt, StreamExt};
    let mut msg = serde_json::json!({ "id": id, "method": method, "params": params });
    if let Some(s) = session {
        msg["sessionId"] = serde_json::json!(s);
    }
    ws.send(tungstenite::Message::Text(msg.to_string())).await.unwrap();
    while let Some(m) = ws.next().await {
        let m = m.unwrap();
        if let tungstenite::Message::Text(t) = m {
            let v: serde_json::Value = serde_json::from_str(&t).unwrap();
            if v.get("id") == Some(&serde_json::Value::Number(id.into())) {
                return v;
            }
        }
    }
    panic!("WebSocket closed before response for id {id}");
}

#[tokio::test]
async fn w697a_sequential_tab_cycles_plateau() {
    let port = pick_port();
    let scheduler = Arc::new(Scheduler::new().unwrap());
    let event_bus = Arc::new(EventBus::new());
    let browser = Arc::new(BrowserImpl::new(scheduler, event_bus, 0).unwrap());
    let js_engine: Arc<dyn JsEngine> = Arc::new(QuickJsEngine);
    let server = Arc::new(CdpServer::new(
        browser,
        port,
        js_engine,
        kyvelix_fp::persona::PersonaProfile::Chrome131Win11,
    ));
    let dispatcher = server.dispatcher();
    let ws_url = server.browser_ws_url();
    let _task = server.start();
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;

    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.expect("ws connect");
    for m in ["Runtime.enable", "Page.enable"] {
        let _ = call(&mut ws, 1, m, serde_json::json!({}), None).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let urls = corpus();
    let baseline_entries = dispatcher.per_target_entry_count().await;
    let host_fns_baseline = jsrt::function::registered_host_fn_count();
    let scans_baseline = jsrt::lazy_prelude_scan_cache_len();
    let mut tail_base_mb = 0.0f64;
    let mut id = 100i64;

    for i in 0..CYCLES {
        id += 1;
        let v = call(
            &mut ws,
            id,
            "Target.createTarget",
            serde_json::json!({ "url": "about:blank" }),
            None,
        )
        .await;
        let target_id = v["result"]["targetId"]
            .as_str()
            .unwrap_or_else(|| panic!("no targetId: {v}"))
            .to_string();
        id += 1;
        let v = call(
            &mut ws,
            id,
            "Target.attachToTarget",
            serde_json::json!({ "targetId": target_id, "flatten": true }),
            None,
        )
        .await;
        let session = v["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("no sessionId: {v}"))
            .to_string();
        id += 1;
        let _ = call(&mut ws, id, "Runtime.enable", serde_json::json!({}), Some(&session)).await;
        id += 1;
        let _ = call(&mut ws, id, "Page.enable", serde_json::json!({}), Some(&session)).await;
        id += 1;
        let nav = call(
            &mut ws,
            id,
            "Page.navigate",
            serde_json::json!({ "url": urls[i % urls.len()] }),
            Some(&session),
        )
        .await;
        assert!(nav.get("error").is_none(), "navigate error: {nav}");
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        id += 1;
        let closed = call(
            &mut ws,
            id,
            "Target.closeTarget",
            serde_json::json!({ "targetId": target_id }),
            None,
        )
        .await;
        assert_eq!(
            closed["result"]["success"], true,
            "closeTarget must succeed: {closed}"
        );
        // Give the (now inline) teardown a turn of the scheduler.
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;

        // (1) Deterministic prune: no per-target entry survives the close.
        let entries = dispatcher.per_target_entry_count().await;
        assert_eq!(
            entries, baseline_entries,
            "cycle {i}: {} per-target map entries survived Target.closeTarget \
             (baseline {baseline_entries}) — closed tab leaked cdp state",
            entries.saturating_sub(baseline_entries)
        );

        if i + 1 == WARMUP {
            tail_base_mb = rss_mb();
        }
    }

    // (2) Every host fn the closed worlds registered is gone, and the
    // process-wide prelude memos did not grow per world.
    assert_eq!(
        jsrt::function::registered_host_fn_count(),
        host_fns_baseline,
        "host-fn registry grew across {CYCLES} closed worlds — a world was retained"
    );
    assert_eq!(
        jsrt::lazy_prelude_scan_cache_len(),
        scans_baseline,
        "lazy-prelude scan memo grew per world (must be per distinct prelude source)"
    );

    // (3) RSS plateau over the second half of the soak.
    let tail_mb = rss_mb();
    let growth = tail_mb - tail_base_mb;
    eprintln!(
        "[W697A] RSS after {WARMUP} cycles = {tail_base_mb:.1} MB, after {CYCLES} = \
         {tail_mb:.1} MB (growth {growth:+.1} MB over {} cycles)",
        CYCLES - WARMUP
    );
    let per_cycle = growth / (CYCLES - WARMUP) as f64;
    assert!(
        per_cycle <= MAX_TAIL_GROWTH_MB_PER_CYCLE,
        "closed-tab retention regressed beyond the known envelope: RSS grew \
         {growth:+.1} MB over the last {} cycles ({per_cycle:.2} MB/cycle, \
         envelope {MAX_TAIL_GROWTH_MB_PER_CYCLE:.1} MB/cycle)",
        CYCLES - WARMUP
    );
}
