//! KYVELIX-W468A: cdp-side tests for the final-round hooks:
//! * W467A visibility scan wiring (@media + @import hidden CSS)
//! * Kyvelix.ready native readiness (no deferred JS DOM materialization)
//! * non-blocking Page.navigate + async event streaming on one WebSocket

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

async fn start_server() -> (u16, String) {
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
    (port, ws_url)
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

async fn eval_value<S>(
    ws: &mut tokio_tungstenite::WebSocketStream<S>,
    session: &str,
    id: i64,
    expr: &str,
) -> serde_json::Value
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let resp = call(
        ws,
        id,
        "Runtime.evaluate",
        serde_json::json!({ "expression": expr, "returnByValue": true, "awaitPromise": false }),
        Some(session),
    )
    .await;
    assert!(resp.get("error").is_none(), "Runtime.evaluate error for `{expr}`: {resp}");
    resp["result"]["result"]["value"].clone()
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
async fn w468a_vis_media_and_import_hidden() {
    let keys = [
        "KYVELIX_EXTRACTION_MODE",
        "KYVELIX_SCRAPE_STUB_GEOMETRY",
        "KYVELIX_SCRAPE_LAZY_CSS",
        "KYVELIX_SCRAPE_INLINE_VIS",
        "KYVELIX_SCRAPE_PERSONA_VIEWPORT",
        "KYVELIX_SCRAPE_VIEWPORT_WIDTH",
        "KYVELIX_SCRAPE_VIEWPORT_HEIGHT",
        "KYVELIX_SCRAPE_PERSONA_SEED",
    ];
    let saved = save_env(&keys);
    for k in &keys[1..] {
        std::env::remove_var(k);
    }
    std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");

    let (_port, ws_url) = start_server().await;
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

    // @media (max-width:9999px) hides .media-hidden; @import data: sheet hides
    // .import-hidden. Both must be excluded from innerText + stub geometry.
    let page = r#"<!doctype html><html><head>
<style>
@media (max-width:9999px){ .media-hidden{display:none} }
@import url("data:text/css,.import-hidden%7Bdisplay%3Anone%7D");
</style>
</head><body>
<div id="visible">VISIBLE_TOKEN</div>
<div class="media-hidden">MEDIA_TOKEN</div>
<div class="import-hidden">IMPORT_TOKEN</div>
</body></html>"#;
    let url = format!("data:text/html,{}", pct(page));
    let nav = call(&mut ws, 5, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "Page.navigate error: {nav}");
    // Wait for the async navigation to commit (loadEventFired streams).
    let mut loaded = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let v = eval_value(
            &mut ws,
            &session,
            100,
            "(function(){try{return document.body && document.body.innerText.indexOf('VISIBLE_TOKEN')>=0;}catch(e){return false;}})()",
        )
        .await;
        if v.as_bool() == Some(true) {
            loaded = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(loaded, "page did not commit");

    let expr = r#"(function(){
        var it = document.body.innerText;
        return JSON.stringify({
            hasVisible: it.indexOf('VISIBLE_TOKEN') >= 0,
            hasMedia: it.indexOf('MEDIA_TOKEN') >= 0,
            hasImport: it.indexOf('IMPORT_TOKEN') >= 0,
            mediaOW: document.querySelector('.media-hidden').offsetWidth,
            importOW: document.querySelector('.import-hidden').offsetWidth
        });
    })()"#;
    let v = eval_value(&mut ws, &session, 6, expr).await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["hasVisible"], serde_json::json!(true), "visible token missing: {out}");
    assert_eq!(out["hasMedia"], serde_json::json!(false), "@media hidden token leaked: {out}");
    assert_eq!(out["hasImport"], serde_json::json!(false), "@import hidden token leaked: {out}");
    assert_eq!(out["mediaOW"], serde_json::json!(0), "@media hidden box must be 0: {out}");
    assert_eq!(out["importOW"], serde_json::json!(0), "@import hidden box must be 0: {out}");

    restore_env(saved);
}

#[tokio::test]
async fn w468a_native_ready_no_materialize() {
    let keys = ["KYVELIX_EXTRACTION_MODE", "KYVELIX_NATIVE_FASTPATH", "KYVELIX_NATIVE_FASTPATH_MIN"];
    let saved = save_env(&keys);
    std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");
    std::env::remove_var("KYVELIX_NATIVE_FASTPATH");
    std::env::remove_var("KYVELIX_NATIVE_FASTPATH_MIN");

    let (_port, ws_url) = start_server().await;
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

    // >16 KiB script-free page with the marker -> deferred native fast path.
    let mut page = String::from("<!doctype html><html><head><title>W468A native</title></head><body><div id=out>W468A-MARKER-42</div>");
    let mut i = 0;
    while page.len() < 20_000 {
        page.push_str(&format!("<p class=c{i}>row {i}</p>", i = i));
        i += 1;
    }
    page.push_str("</body></html>");
    let url = format!("data:text/html,{}", pct(&page));
    let nav = call(&mut ws, 5, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "Page.navigate error: {nav}");

    // Wait for the deferred commit via Kyvelix.ready (no Runtime.evaluate).
    let mut ready = serde_json::Value::Null;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let r = call(
            &mut ws,
            100,
            "Kyvelix.ready",
            serde_json::json!({ "marker": "W468A-MARKER-42" }),
            Some(&session),
        )
        .await;
        let res = r["result"].clone();
        if res.get("ready").and_then(|v| v.as_bool()) == Some(true) {
            ready = res;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(ready["ready"], serde_json::json!(true), "native ready failed: {ready}");
    assert_eq!(ready["native"], serde_json::json!(true), "native flag: {ready}");
    assert_eq!(ready["has_scripts"], serde_json::json!(false), "has_scripts: {ready}");
    assert_eq!(ready["deferred_js_dom"], serde_json::json!(true), "deferred flag: {ready}");
    assert_eq!(ready["found"], serde_json::json!(true), "marker found: {ready}");

    // Kyvelix.extract must answer from the cached native extraction and keep
    // the JS DOM deferred.
    let ex = call(&mut ws, 6, "Kyvelix.extract", serde_json::json!({}), Some(&session)).await;
    let ex = ex["result"].clone();
    assert_eq!(ex["ok"], serde_json::json!(true), "extract: {ex}");
    assert_eq!(ex["deferred_js_dom"], serde_json::json!(true), "extract materialized: {ex}");
    assert!(ex["text"].as_str().unwrap_or("").contains("W468A-MARKER-42"), "marker in text: {ex}");

    // A real Runtime.evaluate still materializes on demand (client parity).
    let rs = eval_value(&mut ws, &session, 7, "document.readyState").await;
    assert_eq!(rs, serde_json::json!("complete"), "readyState after materialize: {rs}");
    let ex2 = call(&mut ws, 8, "Kyvelix.extract", serde_json::json!({}), Some(&session)).await;
    assert_eq!(
        ex2["result"]["deferred_js_dom"],
        serde_json::json!(false),
        "extract after materialize: {}",
        ex2["result"]
    );

    restore_env(saved);
}

#[tokio::test]
async fn w468a_async_navigate_streams_events() {
    // Slow loopback HTTP server: 300 ms before the response body.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { break };
            std::thread::spawn(move || {
                use std::io::{Read, Write};
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf);
                std::thread::sleep(Duration::from_millis(300));
                let body = "<!doctype html><html><head><title>slow</title></head><body><div id=out>SLOW-MARKER</div></body></html>";
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(body.as_bytes());
                let _ = s.flush();
            });
        }
    });

    let (_cdp_port, ws_url) = start_server().await;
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

    let url = format!("http://127.0.0.1:{port}/slow");
    let t0 = Instant::now();
    let nav = call(&mut ws, 5, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    let nav_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert!(nav.get("error").is_none(), "Page.navigate error: {nav}");
    assert!(
        nav_ms < 200.0,
        "Page.navigate must return before the 300 ms fetch (took {nav_ms:.1} ms)"
    );
    assert!(nav["result"]["frameId"].is_string(), "frameId missing: {nav}");
    assert!(nav["result"]["loaderId"].is_string(), "loaderId missing: {nav}");

    // Events must stream to the connection WITHOUT sending another command.
    use futures::StreamExt;
    let mut saw_load = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(rem, ws.next()).await {
            Ok(Some(Ok(tungstenite::Message::Text(t)))) => {
                let v: serde_json::Value = serde_json::from_str(&t).unwrap();
                if v.get("method").and_then(|m| m.as_str()) == Some("Page.loadEventFired") {
                    saw_load = true;
                    break;
                }
            }
            Ok(Some(Ok(_))) => {}
            _ => break,
        }
    }
    assert!(saw_load, "Page.loadEventFired did not stream asynchronously");
    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert!(total_ms >= 250.0, "load event arrived too early ({total_ms:.1} ms)");
}
