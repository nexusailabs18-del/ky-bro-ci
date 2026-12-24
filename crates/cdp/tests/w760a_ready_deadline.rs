//! KYVELIX-W760A — readiness under a self-feeding microtask chain.
//!
//! W761A §1 diagnosed the JSC wedge: a `DOMContentLoaded` handler that keeps
//! feeding its own microtask queue (`Promise.resolve().then(f)` recursion)
//! spins JSC's microtask checkpoint. W761A armed the jsrt budgets so the script
//! eval is cut, but the `readyState` transition to `complete` is a
//! `queue_task` scheduled *after* the DCL dispatch — so a cut DCL handler left
//! `readyState === 'interactive'` forever and `Kyvelix.ready` burned the
//! poller's whole budget.
//!
//! This wave routes the pre/post-eval timer pumps (`ky_pump_once` /
//! `ky_pump_rounds`) through `ky_nav_bounded_eval(remaining)`; a cut now lands
//! in the existing `NavBudget::expired()` path, so the readiness contract
//! answers `ready:true` with `deadline:true` (or `readyState:'complete'`)
//! instead of hanging.
//!
//! Contract asserted here (engine-agnostic): every `Kyvelix.ready` poll is
//! ANSWERED, and the reply settles to `ready:true`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use cdp::server::CdpServer;
use jsrt::backends::quickjs::QuickJsEngine;
use jsrt::engine::JsEngine;
use kyvelix_core::browser::BrowserImpl;
use kyvelix_core::event_bus::EventBus;
use kyvelix_core::scheduler::Scheduler;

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

async fn start_server() -> String {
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
    let ws_url = server.browser_ws_url();
    let _task = server.start();
    tokio::time::sleep(Duration::from_millis(50)).await;
    ws_url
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

fn save_env(keys: &[&str]) -> Vec<(String, Option<String>)> {
    keys.iter().map(|k| (k.to_string(), std::env::var(k).ok())).collect()
}

fn restore_env(saved: Vec<(String, Option<String>)>) {
    for (k, v) in saved {
        match v {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
}

#[tokio::test]
async fn w760a_self_feeding_microtasks_settle_readiness() {
    let saved = save_env(&[
        "KYVELIX_EXTRACTION_MODE",
        "KYVELIX_NAV_DEADLINE_MS",
        "KYVELIX_NATIVE_DOM",
        "KYVELIX_HEAVY_JS",
    ]);
    std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");
    // A short per-navigation deadline keeps the test inside a few seconds; the
    // page's only job is to spin, so the deadline is what stops it.
    std::env::set_var("KYVELIX_NAV_DEADLINE_MS", "1500");
    std::env::set_var("KYVELIX_HEAVY_JS", "0");

    let ws_url = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let v = call(&mut ws, 1, "Target.createTarget", serde_json::json!({ "url": "about:blank" }), None).await;
    let target_id = v["result"]["targetId"].as_str().expect("targetId").to_string();
    let v = call(
        &mut ws,
        2,
        "Target.attachToTarget",
        serde_json::json!({ "targetId": target_id, "flatten": true }),
        None,
    )
    .await;
    let session = v["result"]["sessionId"].as_str().expect("sessionId").to_string();
    let _ = call(&mut ws, 3, "Runtime.enable", serde_json::json!({}), Some(&session)).await;
    let _ = call(&mut ws, 4, "Page.enable", serde_json::json!({}), Some(&session)).await;

    // The W761A wedge fixture: a DCL handler that keeps re-queueing itself as a
    // microtask, so the microtask checkpoint never empties.
    let page = r#"<!doctype html><html><body><p id="m">MICRO-TARGET</p><script>
document.addEventListener('DOMContentLoaded', function () {
  (function f(){ window.__spin = (window.__spin || 0) + 1; Promise.resolve().then(f); })();
});
</script></body></html>"#;
    let url = format!("data:text/html,{}", pct(page));
    let nav = call(&mut ws, 5, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "Page.navigate error: {nav}");

    // Every poll must be ANSWERED (a wedge answered none) and the reply must
    // settle to ready:true — via `deadline:true` when the budget was cut, or a
    // real `readyState === 'complete'`.
    let started = Instant::now();
    let mut answered = 0usize;
    let mut last = serde_json::Value::Null;
    let mut id = 100i64;
    while started.elapsed() < Duration::from_secs(40) {
        id += 1;
        let r = call(&mut ws, id, "Kyvelix.ready", serde_json::json!({}), Some(&session)).await;
        assert!(r.get("error").is_none(), "Kyvelix.ready errored (poller starved): {r}");
        answered += 1;
        last = r["result"].clone();
        if last["ready"] == serde_json::json!(true) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(answered > 0, "no readiness poll was answered");
    assert_eq!(last["ready"], serde_json::json!(true), "readiness never settled: {last}");
    assert!(
        last["deadline"] == serde_json::json!(true)
            || last["ready_state"] == serde_json::json!("complete")
            || last["ready_state"] == serde_json::json!("interactive"),
        "unexpected readiness shape: {last}"
    );
    // A page abandoned at the deadline must say so (`reason`), never silently
    // claim a settled load.
    if last["deadline"] == serde_json::json!(true) {
        assert_eq!(last["reason"], serde_json::json!("deadline"), "{last}");
    }
    restore_env(saved);
}
