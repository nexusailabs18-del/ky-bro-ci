//! KYVELIX-WKA163: a page that tier-0 escalates must perform ZERO sheet
//! fetches.
//!
//! Before the gate, `want_fetch` was true whenever `KYVELIX_VIS_FETCH_CSS=1`
//! and the document carried a same-org `<link rel=stylesheet>`, so a shell that
//! tier-0 was about to escalate still paid the whole bounded fetch (measured
//! 200.9 ms and one sheet for 22 visible chars) and then discarded the plan.
//! The gate decides the tier-0 sufficiency verdict on the *unplanned* DOM
//! before the fetch and refuses it when the page is going to escalate.
//!
//! The assertion is a real HTTP hit counter on the stylesheet path. In
//! extraction mode the page loader does not fetch `<link rel=stylesheet>`
//! (`dispatch.rs` W376A skips stylesheet synthesis under `__extract`), so any
//! hit on `/escalating-*.css` is the vis fetch itself.
//!
//! Fails on ec2ea31 (the escalating page fetches once); passes after the gate.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cdp::server::CdpServer;
use jsrt::backends::quickjs::QuickJsEngine;
use jsrt::engine::JsEngine;
use kyvelix_core::browser::BrowserImpl;
use kyvelix_core::event_bus::EventBus;
use kyvelix_core::scheduler::Scheduler;

fn pick_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn start_cdp() -> String {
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
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            panic!("no response for `{method}` (id {id}) within 20 s");
        }
        match tokio::time::timeout(rem, ws.next()).await {
            Ok(Some(Ok(tungstenite::Message::Text(t)))) => {
                let v: serde_json::Value = serde_json::from_str(&t).unwrap();
                if v.get("id") == Some(&serde_json::Value::Number(id.into())) {
                    return v;
                }
            }
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(e))) => panic!("WebSocket error before response for id {id}: {e}"),
            Ok(None) => panic!("WebSocket closed before response for id {id}"),
            Err(_) => panic!("no response for `{method}` (id {id}) within 20 s"),
        }
    }
}

/// Read one HTTP request head from `s` (bounded).
fn read_head(s: &mut std::net::TcpStream) -> String {
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match s.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 16384 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).to_string()
}

fn escalating_page(css: &str) -> String {
    // >4 KiB of markup/script with a few visible chars: ThinChars, escalate.
    let pad = "<!-- padding for the small-doc gate -->".repeat(180);
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Shell</title>\
<link rel=\"stylesheet\" href=\"{css}\"></head><body>\
<div id=\"app\">Loading...</div>\
<script>var shell = \"{}\";</script>{pad}</body></html>",
        "x".repeat(4000)
    )
}

fn tier0_page(css: &str) -> String {
    // Enough visible text to pass the default 200-char / 0.015-ratio gate.
    let body = "Lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(12);
    let pad = "<!-- padding for the small-doc gate -->".repeat(120);
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Article</title>\
<link rel=\"stylesheet\" href=\"{css}\"></head><body>\
<p>{body}</p>\
<p class=\"ad\">AD-MARKER removed by the fetched sheet.</p>{pad}</body></html>"
    )
}

/// Serve the fixtures on loopback, recording every request path.
fn serve_fixtures(seen: Arc<Mutex<Vec<String>>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let pages = Arc::new((
        escalating_page("/escalating-off.css"),
        escalating_page("/escalating-on.css"),
        tier0_page("/tier0.css"),
    ));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(s) = stream else { break };
            let seen = seen.clone();
            let pages = pages.clone();
            std::thread::spawn(move || {
                let mut s = s;
                let head = read_head(&mut s);
                if head.is_empty() {
                    return; // preconnect / probe socket
                }
                let path = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                if let Ok(mut v) = seen.lock() {
                    v.push(path.clone());
                }
                let (ctype, body) = match path.as_str() {
                    "/escalating-off.html" => ("text/html; charset=utf-8", pages.0.clone()),
                    "/escalating-on.html" => ("text/html; charset=utf-8", pages.1.clone()),
                    "/tier0.html" => ("text/html; charset=utf-8", pages.2.clone()),
                    "/escalating-off.css" | "/escalating-on.css" | "/tier0.css" => {
                        ("text/css; charset=utf-8", ".ad{display:none}".to_string())
                    }
                    _ => {
                        let _ = s.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        let _ = s.flush();
                        return;
                    }
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.write_all(body.as_bytes());
                let _ = s.flush();
            });
        }
    });
    port
}

fn hits(seen: &Arc<Mutex<Vec<String>>>, path: &str) -> usize {
    seen.lock()
        .map(|v| v.iter().filter(|p| p.as_str() == path).count())
        .unwrap_or(0)
}

/// Poll `Kyvelix.textFirstStats` until the record for `suffix` lands.
async fn wait_stats<S>(
    ws: &mut tokio_tungstenite::WebSocketStream<S>,
    session: &str,
    suffix: &str,
) -> serde_json::Value
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    for i in 0..40 {
        let v = call(ws, 100 + i, "Kyvelix.textFirstStats", serde_json::json!({}), Some(session)).await;
        let st = &v["result"];
        if st.is_object()
            && st["url"]
                .as_str()
                .map(|u| u.ends_with(suffix))
                .unwrap_or(false)
        {
            return st.clone();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no Kyvelix.textFirstStats for {suffix}");
}

#[tokio::test]
async fn wka163_escalating_page_fetches_zero_sheets() {
    let keys = [
        "KYVELIX_EXTRACTION_MODE",
        "KYVELIX_VIS_FETCH_CSS",
        "KYVELIX_VIS_DEBUG",
        "KYVELIX_NATIVE_FASTPATH_MIN",
        "KYVELIX_TIER0_MIN_CHARS",
        "KYVELIX_TIER0_MIN_RATIO",
        "KYVELIX_TIER0_REQUIRE_MARKER",
        "KYVELIX_TIER0_REQUIRE_SELECTOR",
        "KYVELIX_VIS_CSS_MAX",
        "KYVELIX_VIS_CSS_BYTES",
        "KYVELIX_VIS_CSS_TIMEOUT_MS",
        "KYVELIX_VIS_CSS_PARTIAL",
        "KYVELIX_VIS_CSS",
        "KYVELIX_TEXTFIRST",
    ];
    let saved: Vec<(String, Option<String>)> =
        keys.iter().map(|k| ((*k).to_string(), std::env::var(*k).ok())).collect();
    for k in keys {
        std::env::remove_var(k);
    }
    std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");
    std::env::set_var("KYVELIX_VIS_DEBUG", "1");
    // Keep the fixture under the 16 KiB small-doc gate while still exercising
    // the real fetch path.
    std::env::set_var("KYVELIX_NATIVE_FASTPATH_MIN", "4096");

    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let port = serve_fixtures(seen.clone());
    let ws_url = start_cdp().await;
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

    // (1) Fetch OFF: the extraction-mode loader must not request the sheet.
    std::env::remove_var("KYVELIX_VIS_FETCH_CSS");
    let url = format!("http://127.0.0.1:{port}/escalating-off.html");
    let nav = call(&mut ws, 10, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "navigate off: {nav}");
    let st = wait_stats(&mut ws, &session, "/escalating-off.html").await;
    assert_eq!(st["skipped"], serde_json::json!(false), "off arm must escalate: {st}");
    assert_eq!(
        hits(&seen, "/escalating-off.css"),
        0,
        "fetch off: page loader requested the sheet (test assumption broken)"
    );

    // (2) Fetch ON, escalating page: THE FIX — zero sheet fetches.
    std::env::set_var("KYVELIX_VIS_FETCH_CSS", "1");
    let url = format!("http://127.0.0.1:{port}/escalating-on.html");
    let nav = call(&mut ws, 11, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "navigate on: {nav}");
    let st = wait_stats(&mut ws, &session, "/escalating-on.html").await;
    assert_eq!(st["sufficient"], serde_json::json!(false), "escalating page must not be sufficient: {st}");
    assert_eq!(st["skipped"], serde_json::json!(false), "escalating page must escalate: {st}");
    assert_eq!(
        hits(&seen, "/escalating-on.css"),
        0,
        "WKA163: escalating page paid for a sheet it cannot use: {st}"
    );

    // (3) Fetch ON, sufficient page: the gate must not over-block.
    let url = format!("http://127.0.0.1:{port}/tier0.html");
    let nav = call(&mut ws, 12, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "navigate tier0: {nav}");
    let st = wait_stats(&mut ws, &session, "/tier0.html").await;
    assert_eq!(st["skipped"], serde_json::json!(true), "tier-0 page must still skip: {st}");
    assert!(
        hits(&seen, "/tier0.css") >= 1,
        "WKA163 over-blocked: sufficient page did not fetch its sheet: {st}"
    );

    for (k, val) in saved {
        match val {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
}
