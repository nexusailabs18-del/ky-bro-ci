//! KYVELIX-W691A — the document-fetch retry must reuse ONE client, so a
//! `Set-Cookie` learned on a FAILED attempt's redirect hops is still sent on
//! the retried document request.
//!
//! W682A added the bounded document-fetch retry (`KYVELIX_NAV_FETCH_ATTEMPTS`,
//! default 2) but rebuilt `NetClient` per attempt, which threw the cookie jar
//! away with it: a 302 that established a session and then hit a transient
//! transport error re-requested the target un-cookied — the classic
//! "login redirect → session cookie → flaky hop → bounce back to login".
//!
//! The fixture drives exactly that shape on loopback:
//!   attempt 1: GET /start → 302 + `Set-Cookie: s=1` → GET /next → the server
//!              closes with no response bytes (EOF before the head: the h1
//!              stale-connection retry swallows one hit, the document-fetch
//!              retry then sees a transient error);
//!   attempt 2: GET /start again — the assertion is that THIS request carries
//!              `Cookie: s=1` — then the same redirect chain, with /next now
//!              answering 200, commits.
//!
//! Without the fix the second `/start` is sent from a fresh, empty jar and the
//! page never sees the cookie.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
    // Bounded: a hung command must FAIL the test, not stall the whole cdp
    // suite (which runs with --test-threads=1).
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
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

async fn eval_text<S>(
    ws: &mut tokio_tungstenite::WebSocketStream<S>,
    session: &str,
    id: i64,
    expr: &str,
) -> String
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
    resp["result"]["result"]["value"].as_str().unwrap_or("").to_string()
}

/// Read one HTTP request head from `s` (bounded), returning the raw head.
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

fn header_value(head: &str, name: &str) -> Option<String> {
    for line in head.split("\r\n").skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case(name) {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

/// W691A: `Set-Cookie` from a failed attempt's redirect hop must survive the
/// retry (same client → same jar).
#[tokio::test]
async fn w691a_nav_retry_keeps_cookies_from_failed_attempt() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let start_hits = Arc::new(AtomicUsize::new(0));
    let next_hits = Arc::new(AtomicUsize::new(0));
    // Cookie header of every `/start` request, in arrival order.
    let start_cookies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    {
        let start_hits = start_hits.clone();
        let next_hits = next_hits.clone();
        let start_cookies = start_cookies.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(s) = stream else { break };
                let start_hits = start_hits.clone();
                let next_hits = next_hits.clone();
                let start_cookies = start_cookies.clone();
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
                    if path.starts_with("/start") {
                        start_hits.fetch_add(1, Ordering::SeqCst);
                        if let Ok(mut v) = start_cookies.lock() {
                            v.push(header_value(&head, "Cookie").unwrap_or_default());
                        }
                        let _ = s.write_all(
                            b"HTTP/1.1 302 Found\r\n\
                              Location: /next\r\n\
                              Set-Cookie: s=1; Path=/\r\n\
                              Content-Length: 0\r\n\
                              Connection: close\r\n\r\n",
                        );
                        let _ = s.flush();
                        return;
                    }
                    if path.starts_with("/next") {
                        let n = next_hits.fetch_add(1, Ordering::SeqCst);
                        if n < 2 {
                            // Attempt 1's redirect target: close with NO
                            // response bytes. The h1 reader reports
                            // `MalformedHttp("EOF before response head")`, which
                            // its own stale-connection retry swallows exactly
                            // once (a second hit) and which the document-fetch
                            // retry then treats as transient — so attempt 2's
                            // hop succeeds below. (Deliberately not a mid-body
                            // truncation: that is `unexpected EOF inside body`,
                            // correctly NOT retried, and no SO_LINGER trick is
                            // available on stable std.)
                            return;
                        }
                        let body = "<!doctype html><html><body><div id=\"tok\">NEXT-OK-MARKER</div></body></html>";
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = s.write_all(head.as_bytes());
                        let _ = s.write_all(body.as_bytes());
                        let _ = s.flush();
                        return;
                    }
                    let _ = s.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                });
            }
        });
    }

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

    let url = format!("http://127.0.0.1:{port}/start");
    let nav = call(&mut ws, 5, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "Page.navigate error: {nav}");

    // Poll for the committed document.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut text = String::new();
    let mut id = 100;
    while Instant::now() < deadline {
        id += 1;
        text = eval_text(
            &mut ws,
            &session,
            id,
            "(document.body && document.body.textContent) || ''",
        )
        .await;
        if text.contains("NEXT-OK-MARKER") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        text.contains("NEXT-OK-MARKER"),
        "the navigation must commit after the retry (got {text:?}); /start hits = {}, /next hits = {}",
        start_hits.load(Ordering::SeqCst),
        next_hits.load(Ordering::SeqCst)
    );

    let hits = start_hits.load(Ordering::SeqCst);
    assert!(
        hits >= 2,
        "W691A fixture precondition: the first attempt must fail so the document \
         fetch retries (/start hits = {hits}, /next hits = {})",
        next_hits.load(Ordering::SeqCst)
    );
    let cookies = start_cookies.lock().unwrap().clone();
    let last = cookies.last().cloned().unwrap_or_default();
    assert!(
        last.contains("s=1"),
        "W691A: the RETRIED document request must carry the cookie the failed \
         attempt's redirect hop set — per-attempt clients dropped it. /start \
         cookie headers = {cookies:?}"
    );
}
