//! KYVELIX-WKA163 — the over-cap residual (`docs/text-scraper.md`): a page whose
//! same-org sheet set is larger than `KYVELIX_VIS_CSS_MAX` gets no external
//! rules at all, because the plan is complete-set-or-nothing. The github page
//! loses 219 words this way. The cap is an operator knob, but until now "no run
//! at a raised cap exists", so the recovery was unproven.
//!
//! Two arms over the same page (5 same-org sheets, each hiding one token):
//!   A. default cap (2)   -> 0 sheet requests, every token still in the text
//!                           (the residual, reproduced)
//!   B. cap = 5           -> 5 sheet requests, no token in the text
//!                           (the raised-cap recovery, measured)
//!
//! Arm A is what makes arm B meaningful: it shows the tokens are only reachable
//! through the fetch, not through the inline plan.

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

const SHEETS: usize = 5;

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

/// A page with one same-org sheet per token, no script, prose well above the
/// size floor so the tier-0 verdict is `sufficient` (the gate fetches for it).
fn over_cap_page() -> String {
    let mut body = String::new();
    for i in 0..10 {
        body.push_str(&format!(
            "<p>Paragraph {i} of the article body: ordinary prose that is real content and keeps the document above the size floor.</p>"
        ));
    }
    for n in 1..=SHEETS {
        body.push_str(&format!(
            "<p class=\"cap{n}hidden\">CAP{n}_HIDDEN_TOKEN</p>"
        ));
    }
    let pad = "<!-- padding for the small-doc gate -->".repeat(140);
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Over cap</title>{links}</head>\
<body>{body}{pad}</body></html>",
        links = (1..=SHEETS)
            .map(|n| format!("<link rel=\"stylesheet\" href=\"/cap{n}.css\">"))
            .collect::<String>()
    )
}

fn token(n: usize) -> String {
    format!("CAP{n}_HIDDEN_TOKEN")
}

/// Serve the page + its 5 sheets on loopback, recording every request path.
fn serve_fixtures(seen: Arc<Mutex<Vec<String>>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let page = Arc::new(over_cap_page());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(s) = stream else { break };
            let seen = seen.clone();
            let page = page.clone();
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
                // Both arms get their own URL: the tier-0 record that
                // `Kyvelix.textFirstStats` reports is per TARGET, so reusing
                // one URL lets arm B read arm A's record and see zero sheet
                // requests (measured: the raised-cap arm failed on exactly
                // that).
                let (ctype, body) = if path == "/over-cap.html" || path == "/over-cap-b.html" {
                    ("text/html; charset=utf-8", page.as_str().to_string())
                } else if let Some(n) = path
                    .strip_prefix("/cap")
                    .and_then(|r| r.strip_suffix(".css"))
                    .and_then(|r| r.parse::<usize>().ok())
                {
                    if (1..=SHEETS).contains(&n) {
                        (
                            "text/css; charset=utf-8",
                            format!(".cap{n}hidden{{display:none}}"),
                        )
                    } else {
                        let _ = s.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        let _ = s.flush();
                        return;
                    }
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

/// The sheet requests are issued by the navigation's own task, so the tier-0
/// record can be published a hair before the last one is logged. Wait for the
/// set to arrive; the caller still asserts the exact count.
async fn wait_css_requests(seen: &Arc<Mutex<Vec<String>>>, expected: usize) {
    for _ in 0..60 {
        if css_requests(seen) >= expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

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
async fn wka163_over_cap_residual_and_raised_cap_recovery() {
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

    // One URL per arm: the tier-0 record `Kyvelix.textFirstStats` reports is
    // per target, so a shared URL would let arm B poll up arm A's record and
    // read zero sheet requests before its own navigation had fetched any.
    let url = format!("http://127.0.0.1:{port}/over-cap.html");
    let url_b = format!("http://127.0.0.1:{port}/over-cap-b.html");

    // (A) default cap (2 < 5 sheets): the plan is withheld, so no sheet is
    // requested and every hidden token survives — the github residual shape.
    let nav = call(&mut ws, 10, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "navigate over-cap (default cap): {nav}");
    let st = wait_stats(&mut ws, &session, "/over-cap.html").await;
    assert_eq!(
        st["reason"],
        serde_json::json!("sufficient"),
        "the over-cap page must be sufficient on its own (otherwise the fetch gate, not the cap, is the blocker): {st}"
    );
    assert_eq!(
        css_requests(&seen),
        0,
        "(A) over-cap must not read a single sheet (complete-set-or-nothing): {st}"
    );
    let text_a = extract_text(&mut ws, &session, 20).await;
    for n in 1..=SHEETS {
        assert!(
            text_a.contains(&token(n)),
            "(A) residual: token {n} is lost only because the sheet set is over the cap: {text_a}"
        );
    }

    // (B) cap raised to the whole same-org set: every sheet is fetched and the
    // tokens the sheets hide leave the text — the recovery the knob buys.
    std::env::set_var("KYVELIX_VIS_CSS_MAX", SHEETS.to_string());
    let seen_before = css_requests(&seen);
    let nav = call(&mut ws, 11, "Page.navigate", serde_json::json!({ "url": url_b }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "navigate over-cap (raised cap): {nav}");
    let st = wait_stats(&mut ws, &session, "/over-cap-b.html").await;
    assert_eq!(st["reason"], serde_json::json!("sufficient"), "raised-cap reason: {st}");
    wait_css_requests(&seen, seen_before + SHEETS).await;
    assert_eq!(
        css_requests(&seen) - seen_before,
        SHEETS,
        "(B) a raised cap must fetch the whole same-org set, once each: {st}"
    );
    for n in 1..=SHEETS {
        assert_eq!(hits(&seen, &format!("/cap{n}.css")), 1, "sheet {n} fetched exactly once");
    }
    let text_b = extract_text(&mut ws, &session, 21).await;
    for n in 1..=SHEETS {
        assert!(
            !text_b.contains(&token(n)),
            "(B) the fetched sheets must hide token {n}: {text_b}"
        );
    }
    // The prose the page actually carries is untouched by the plan.
    assert!(
        text_b.contains("Paragraph 9 of the article body"),
        "(B) the plan must not remove real content: {text_b}"
    );

    std::env::remove_var("KYVELIX_VIS_CSS_MAX");
    for (k, val) in saved {
        match val {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
}
