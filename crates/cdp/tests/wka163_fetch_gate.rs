//! KYVELIX-WKA163 (rev 2) — gate the fetch on the *reason*, not "insufficient".
//!
//! The first gate refused the fetch whenever the unplanned verdict was not
//! `Sufficient`. That is wrong for the shape gates: hiding can remove an
//! interstitial phrase (`block-shape`) or a bare placeholder slot
//! (`unresolved:placeholder`), so the fetch could have turned an escalating
//! page into a skipping one (the demo1 SPA case). The revised gate fetches when
//! the unplanned verdict is one hiding can repair, plus `sufficient` itself
//! (the tier0-hides case the fetch is meant to prune), and refuses only for the
//! reasons hiding provably cannot change.
//!
//! Seven cases:
//!   1. thin `text-thin:chars` page        -> 0 fetches (the measured defect)
//!   2. hidden placeholder slot            -> 1 fetch, skipped:true
//!   3. hidden interstitial phrase         -> 1 fetch, skipped:true
//!   4. thin page with no sheet            -> 0 fetches, still escalates
//!   5. plain `sufficient` page (control)  -> 1 fetch, skipped:true
//!   6. `unresolved:marker` on that page   -> 0 fetches
//!   7. `unresolved:selector` on that page -> 0 fetches
//!
//! 5 is the control for 6 and 7: the same document, without the requirement,
//! is a `sufficient` verdict and therefore inside the fetch set. The two
//! requirement arms prove the frame's own override (the marker is passed into
//! the gate, the selector is queried after a `sufficient` verdict) lands in the
//! refuse set — dropping either override would make these pages pay for a sheet
//! that cannot satisfy the requirement.
//!
//! NOT RUN in the lane (no compiler); this file is the measurement.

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


fn thin_escalating_page(css: &str) -> String {
    // 22-ish visible chars + a script: ThinChars, escalate.
    let pad = "<!-- padding for the small-doc gate -->".repeat(140);
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Shell</title>\
<link rel=\"stylesheet\" href=\"{css}\"></head><body>\
<div id=\"app\">Loading...</div>\
<script>var shell = \"{}\";</script>{pad}</body></html>",
        "x".repeat(4000)
    )
}

fn placeholder_page(css: &str) -> String {
    // Sufficient by size, but a bare `Loading` slot + script => UnresolvedPlaceholder.
    let mut body = String::new();
    for i in 0..10 {
        body.push_str(&format!(
            "<p>Paragraph {i} of the article body: ordinary prose that is real content and keeps the document above the size floor.</p>"
        ));
    }
    body.push_str("<p id=\"slot\" class=\"hidden\">Loading</p>");
    body.push_str("<script>var boot = 1;</script>");
    let pad = "<!-- padding for the small-doc gate -->".repeat(140);
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Placeholder</title>\
<link rel=\"stylesheet\" href=\"{css}\"></head><body>{body}{pad}</body></html>"
    )
}

fn interstitial_page(css: &str) -> String {
    // <= 600 chars, <= 1 script, a gate phrase => Interstitial; hiding the
    // phrase block leaves enough prose for Sufficient.
    let mut body = String::new();
    for i in 0..4 {
        body.push_str(&format!(
            "<p>Paragraph {i} of the article body: ordinary prose that is real content.</p>"
        ));
    }
    body.push_str("<p class=\"hidden\">Access denied. Please verify you are human.</p>");
    let pad = "<!-- padding for the small-doc gate -->".repeat(140);
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Article</title>\
<link rel=\"stylesheet\" href=\"{css}\"></head><body>{body}{pad}</body></html>"
    )
}

fn thin_no_sheet_page() -> String {
    let pad = "<!-- padding for the small-doc gate -->".repeat(140);
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Thin</title></head>\
<body><div>Loading...</div>{pad}</body></html>"
    )
}

/// Prose the gate calls `Sufficient` with no plan at all: the control arm for
/// the require-marker / require-selector arms below.
fn sufficient_page(css: &str) -> String {
    let mut body = String::new();
    for i in 0..10 {
        body.push_str(&format!(
            "<p>Paragraph {i} of the article body: ordinary prose that is real content and keeps the document above the size floor.</p>"
        ));
    }
    let pad = "<!-- padding for the small-doc gate -->".repeat(140);
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Article</title>\
<link rel=\"stylesheet\" href=\"{css}\"></head><body>{body}{pad}</body></html>"
    )
}

/// Serve the fixtures on loopback, recording every request path.
fn serve_fixtures(seen: Arc<Mutex<Vec<String>>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let pages: Arc<Vec<(String, String)>> = Arc::new(vec![
        ("/thin-escalating.html".to_string(), thin_escalating_page("/thin-escalating.css")),
        ("/placeholder.html".to_string(), placeholder_page("/placeholder.css")),
        ("/interstitial.html".to_string(), interstitial_page("/interstitial.css")),
        ("/thin-no-sheet.html".to_string(), thin_no_sheet_page()),
        ("/sufficient.html".to_string(), sufficient_page("/sufficient.css")),
        ("/sufficient-marker.html".to_string(), sufficient_page("/sufficient-marker.css")),
        ("/sufficient-selector.html".to_string(), sufficient_page("/sufficient-selector.css")),
    ]);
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
                let (ctype, body) = if path.ends_with(".css") {
                    ("text/css; charset=utf-8", ".hidden{display:none}".to_string())
                } else if let Some((_, body)) = pages.iter().find(|(p, _)| *p == path) {
                    ("text/html; charset=utf-8", body.clone())
                } else {
                    let _ = s.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    let _ = s.flush();
                    return;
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

fn css_requests(seen: &Arc<Mutex<Vec<String>>>) -> usize {
    seen.lock()
        .map(|v| v.iter().filter(|p| p.ends_with(".css")).count())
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

async fn extract_text<S>(
    ws: &mut tokio_tungstenite::WebSocketStream<S>,
    session: &str,
    id: i64,
) -> String
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let v = call(ws, id, "Kyvelix.extract", serde_json::json!({}), Some(session)).await;
    v["result"]["text"].as_str().unwrap_or("").to_string()
}

#[tokio::test]
async fn wka163_fetch_gate_reasons() {
    let keys = [
        "KYVELIX_EXTRACTION_MODE",
        "KYVELIX_VIS_FETCH_CSS",
        "KYVELIX_VIS_DEBUG",
        "KYVELIX_NATIVE_FASTPATH_MIN",
        "KYVELIX_TIER0_MIN_CHARS",
        "KYVELIX_TIER0_MIN_RATIO",
        "KYVELIX_TIER0_REQUIRE_MARKER",
        "KYVELIX_TIER0_REQUIRE_SELECTOR",
        "KYVELIX_TIER0_UNRESOLVED",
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
    std::env::set_var("KYVELIX_VIS_FETCH_CSS", "1");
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

    // (1) ThinChars: the measured defect stays fixed — 0 fetches.
    let url = format!("http://127.0.0.1:{port}/thin-escalating.html");
    let nav = call(&mut ws, 10, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "navigate thin: {nav}");
    let st = wait_stats(&mut ws, &session, "/thin-escalating.html").await;
    assert_eq!(st["reason"], serde_json::json!("text-thin:chars"), "ThinChars reason: {st}");
    assert_eq!(st["skipped"], serde_json::json!(false), "thin page escalates: {st}");
    assert_eq!(
        hits(&seen, "/thin-escalating.css"),
        0,
        "(1) ThinChars is hopeless: the gate must refuse the fetch: {st}"
    );

    // (2) UnresolvedPlaceholder: hiding the slot can repair it -> 1 fetch, skip.
    let url = format!("http://127.0.0.1:{port}/placeholder.html");
    let nav = call(&mut ws, 11, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "navigate placeholder: {nav}");
    let st = wait_stats(&mut ws, &session, "/placeholder.html").await;
    assert_eq!(st["reason"], serde_json::json!("sufficient"), "planned verdict: {st}");
    assert_eq!(st["skipped"], serde_json::json!(true), "placeholder page must skip after the fetch: {st}");
    assert!(
        hits(&seen, "/placeholder.css") >= 1,
        "(2) the fixable placeholder must fetch its sheet: {st}"
    );
    let text = extract_text(&mut ws, &session, 20).await;
    assert!(!text.contains("Loading"), "the fetched sheet hid the slot: {text}");

    // (3) Interstitial: hiding the gate phrase can repair it -> 1 fetch, skip.
    let url = format!("http://127.0.0.1:{port}/interstitial.html");
    let nav = call(&mut ws, 12, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "navigate interstitial: {nav}");
    let st = wait_stats(&mut ws, &session, "/interstitial.html").await;
    assert_eq!(st["reason"], serde_json::json!("sufficient"), "planned verdict: {st}");
    assert_eq!(st["skipped"], serde_json::json!(true), "interstitial page must skip after the fetch: {st}");
    assert!(
        hits(&seen, "/interstitial.css") >= 1,
        "(3) the fixable interstitial must fetch its sheet: {st}"
    );
    let text = extract_text(&mut ws, &session, 21).await;
    assert!(
        !text.to_ascii_lowercase().contains("access denied"),
        "the fetched sheet hid the interstitial phrase: {text}"
    );

    // (4) Thin page with no sheet: no fetch to make, still escalates.
    let css_before = css_requests(&seen);
    let url = format!("http://127.0.0.1:{port}/thin-no-sheet.html");
    let nav = call(&mut ws, 13, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "navigate no-sheet: {nav}");
    let st = wait_stats(&mut ws, &session, "/thin-no-sheet.html").await;
    assert_eq!(st["reason"], serde_json::json!("text-thin:chars"), "no-sheet thin reason: {st}");
    assert_eq!(st["skipped"], serde_json::json!(false), "no-sheet thin page escalates: {st}");
    assert_eq!(
        css_requests(&seen),
        css_before,
        "(4) a page with no sheet must not cause any CSS request: {st}"
    );

    // (5) Control: a plain `sufficient` page is inside the fetch set, so the
    // same document must fetch once when no requirement is set.
    let url = format!("http://127.0.0.1:{port}/sufficient.html");
    let nav = call(&mut ws, 14, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "navigate sufficient: {nav}");
    let st = wait_stats(&mut ws, &session, "/sufficient.html").await;
    assert_eq!(st["reason"], serde_json::json!("sufficient"), "control verdict: {st}");
    assert_eq!(st["skipped"], serde_json::json!(true), "control page skips: {st}");
    assert!(
        hits(&seen, "/sufficient.css") >= 1,
        "(5) control: a sufficient page fetches its sheet: {st}"
    );

    // (6) UnresolvedMarker: the required marker is absent, and hiding can never
    // add text -> the gate must refuse the same page's sheet.
    std::env::set_var("KYVELIX_TIER0_REQUIRE_MARKER", "SKU-99831");
    let url = format!("http://127.0.0.1:{port}/sufficient-marker.html");
    let nav = call(&mut ws, 15, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "navigate marker: {nav}");
    let st = wait_stats(&mut ws, &session, "/sufficient-marker.html").await;
    assert_eq!(st["reason"], serde_json::json!("unresolved:marker"), "marker verdict: {st}");
    assert_eq!(st["skipped"], serde_json::json!(false), "marker page escalates: {st}");
    assert_eq!(
        hits(&seen, "/sufficient-marker.css"),
        0,
        "(6) an absent required marker is hopeless: the gate must refuse the fetch: {st}"
    );
    std::env::remove_var("KYVELIX_TIER0_REQUIRE_MARKER");

    // (7) UnresolvedSelector: same shape, the requirement is a node hiding
    // cannot create -> 0 fetches.
    std::env::set_var("KYVELIX_TIER0_REQUIRE_SELECTOR", ".product-price");
    let url = format!("http://127.0.0.1:{port}/sufficient-selector.html");
    let nav = call(&mut ws, 16, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "navigate selector: {nav}");
    let st = wait_stats(&mut ws, &session, "/sufficient-selector.html").await;
    assert_eq!(st["reason"], serde_json::json!("unresolved:selector"), "selector verdict: {st}");
    assert_eq!(st["skipped"], serde_json::json!(false), "selector page escalates: {st}");
    assert_eq!(
        hits(&seen, "/sufficient-selector.css"),
        0,
        "(7) a missing required selector is hopeless: the gate must refuse the fetch: {st}"
    );
    std::env::remove_var("KYVELIX_TIER0_REQUIRE_SELECTOR");

    for (k, val) in saved {
        match val {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
}
