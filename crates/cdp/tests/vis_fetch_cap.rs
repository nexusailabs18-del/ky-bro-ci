//! The same-org sheet cap is a *budget* boundary, not a classifier defect.
//!
//! `WORKTRACK.md` §5 records the last named precision residual (github: 219
//! words behind `github.githubassets.com`) as "sheets are same-org but exceed
//! `KYVELIX_VIS_CSS_MAX`". This pins what that means, offline and without the
//! live network:
//!
//!   1. shipped cap (2) over a 5-sheet same-org cascade -> no CSS request at
//!      all; the hidden tokens stay in the reply (complete-or-nothing refuses
//!      the fetch rather than applying a partial cascade).
//!   2. `KYVELIX_VIS_CSS_MAX` = the document's distinct sheet count -> every
//!      sheet is fetched and every hidden token is gone.
//!
//! So the residual moves with the cap — a per-navigation latency budget the
//! shipped default deliberately keeps at 2 — and the dispatch path needs no
//! special case for it.

use std::collections::HashMap;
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

/// Same-org sheets of the fixture cascade — more than the shipped cap (2).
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

/// A page whose whole screen cascade is `SHEETS` same-org stylesheets, one
/// hidden token each. Prose is over `block_shape`'s 600-char bound and the
/// markup is over the small-doc floor, so the tier-0 verdict is `sufficient`.
fn over_cap_page(prefix: &str) -> String {
    let mut head = String::new();
    let mut body = String::new();
    for i in 1..=SHEETS {
        head.push_str(&format!("<link rel=\"stylesheet\" href=\"/{prefix}-cap{i}.css\">"));
        body.push_str(&format!("<p class=\"hid{i}\">CAP{i}_HIDDEN_TOKEN</p>"));
    }
    for i in 0..32 {
        body.push_str(&format!(
            "<p>Paragraph {i} of the article body: ordinary prose that is real content and keeps the document above the size floor.</p>"
        ));
    }
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Over cap</title>{head}</head>\
<body>{body}</body></html>"
    )
}

fn cap_css(i: usize) -> String {
    format!(".hid{i}{{display:none}}")
}

/// Serve the fixtures on loopback, recording every request path.
fn serve_fixtures(seen: Arc<Mutex<Vec<String>>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut pages: HashMap<String, (String, String)> = HashMap::new();
    for prefix in ["a", "b"] {
        pages.insert(
            format!("/over-cap-{prefix}.html"),
            (
                "text/html; charset=utf-8".to_string(),
                over_cap_page(prefix),
            ),
        );
        for i in 1..=SHEETS {
            pages.insert(
                format!("/{prefix}-cap{i}.css"),
                ("text/css; charset=utf-8".to_string(), cap_css(i)),
            );
        }
    }
    let pages = Arc::new(pages);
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
                let Some((ctype, body)) = pages.get(path.as_str()) else {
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
async fn vis_fetch_cap_is_a_budget_boundary() {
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

    // (1) Shipped cap (2) over a 5-sheet cascade: the fetch is refused whole —
    // complete-or-nothing never applies a partial cascade.
    let url = format!("http://127.0.0.1:{port}/over-cap-a.html");
    let nav = call(&mut ws, 10, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "navigate over-cap-a: {nav}");
    let st = wait_stats(&mut ws, &session, "/over-cap-a.html").await;
    assert_eq!(st["reason"], serde_json::json!("sufficient"), "unplanned verdict: {st}");
    assert_eq!(st["skipped"], serde_json::json!(true), "tier-0 answers: {st}");
    assert_eq!(
        css_requests(&seen),
        0,
        "(1) over cap is refused outright: not one sheet may be fetched: {st}"
    );
    let text = extract_text(&mut ws, &session, 20).await;
    for i in 1..=SHEETS {
        assert!(
            text.contains(&format!("CAP{i}_HIDDEN_TOKEN")),
            "(1) sheet {i} was not read, so its hidden token must stay: {text}"
        );
    }

    // (2) Cap raised to the document's distinct sheet count: the cascade
    // completes and every hidden token is pruned.
    std::env::set_var("KYVELIX_VIS_CSS_MAX", SHEETS.to_string());
    let url = format!("http://127.0.0.1:{port}/over-cap-b.html");
    let nav = call(&mut ws, 11, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "navigate over-cap-b: {nav}");
    let st = wait_stats(&mut ws, &session, "/over-cap-b.html").await;
    assert_eq!(st["skipped"], serde_json::json!(true), "tier-0 answers: {st}");
    for i in 1..=SHEETS {
        assert!(
            hits(&seen, &format!("/b-cap{i}.css")) >= 1,
            "(2) a complete cascade needs sheet {i}: {st}"
        );
    }
    let text = extract_text(&mut ws, &session, 21).await;
    for i in 1..=SHEETS {
        assert!(
            !text.contains(&format!("CAP{i}_HIDDEN_TOKEN")),
            "(2) sheet {i} was fetched, so its hidden token must be gone: {text}"
        );
    }

    for (k, val) in saved {
        match val {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
}
