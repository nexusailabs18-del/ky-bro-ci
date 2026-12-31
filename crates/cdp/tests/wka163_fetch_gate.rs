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
//! Five cases:
//!   1. thin `text-thin:chars` page        -> 0 fetches (the measured defect)
//!   2. hidden placeholder slot            -> 1 fetch, skipped:true
//!   3. hidden interstitial phrase         -> 1 fetch, skipped:true
//!   4. thin page with no sheet            -> 0 fetches, still escalates
//!   5. marker split by a hidden inline node -> 1 fetch, skipped:true (A8)
//!
//! Plus the over-cap pair (6/7) that pins the documented github residual: at
//! the 2-sheet default a three-same-org-sheet page is `same-org-over-cap` and
//! fetches nothing; at `KYVELIX_VIS_CSS_MAX=3` the same page fetches its whole
//! cascade and the sheet-hidden token drops.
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

fn marker_splice_page(css: &str) -> String {
    // Real prose above the size floor, then `MARK` + hidden `X` + `ER_TOKEN`
    // with no whitespace between the inline spans: the unplanned text reads
    // `MARKXER_TOKEN`, so the required marker `MARKER_TOKEN` is absent. Hiding
    // `.icon` drops the `X` and splices its neighbours into the marker.
    let mut body = String::new();
    for i in 0..4 {
        body.push_str(&format!(
            "<p>Paragraph {i} of the article body: ordinary prose that is real content and keeps the document above the size floor.</p>"
        ));
    }
    body.push_str(
        "<p>Status: <span>MARK</span><span class=\"icon\">X</span><span>ER_TOKEN</span>.</p>",
    );
    body.push_str("<script>var boot = 1;</script>");
    let pad = "<!-- padding for the small-doc gate -->".repeat(140);
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Marker</title>\
<link rel=\"stylesheet\" href=\"{css}\"></head><body>{body}{pad}</body></html>"
    )
}

fn overcap_page() -> String {
    // The github shape in miniature: every screen sheet is same-org (github's
    // live sheets come from its asset CDN, which `SAME_ORG_CDN_SUFFIXES` admits
    // the same way), but there are more of them than the 2-sheet cap. No script,
    // so the page answers tier-0: any `.css` request below is the vis fetch,
    // not a page load.
    let mut body = String::new();
    for i in 0..4 {
        body.push_str(&format!(
            "<p>Paragraph {i} of the article body: ordinary prose that is real content and keeps the document above the size floor.</p>"
        ));
    }
    body.push_str("<p class=\"hidden\">OVERCAP_HIDDEN_TOKEN</p>");
    let pad = "<!-- padding for the small-doc gate -->".repeat(140);
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>OverCap</title>\
<link rel=\"stylesheet\" href=\"/cap1.css\"><link rel=\"stylesheet\" href=\"/cap2.css\">\
<link rel=\"stylesheet\" href=\"/cap3.css\"></head><body>{body}{pad}</body></html>"
    )
}

/// Serve the fixtures on loopback, recording every request path.
fn serve_fixtures(seen: Arc<Mutex<Vec<String>>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let pages = Arc::new((
        thin_escalating_page("/thin-escalating.css"),
        placeholder_page("/placeholder.css"),
        interstitial_page("/interstitial.css"),
        thin_no_sheet_page(),
        overcap_page(),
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
                    "/thin-escalating.html" => ("text/html; charset=utf-8", pages.0.clone()),
                    "/placeholder.html" => ("text/html; charset=utf-8", pages.1.clone()),
                    "/interstitial.html" => ("text/html; charset=utf-8", pages.2.clone()),
                    "/thin-no-sheet.html" => ("text/html; charset=utf-8", pages.3.clone()),
                    "/overcap.html" | "/overcap3.html" => {
                        ("text/html; charset=utf-8", pages.4.clone())
                    },
                    "/cap1.css" | "/cap2.css" | "/cap3.css" => {
                        ("text/css; charset=utf-8", ".hidden{display:none}".to_string())
                    },
                    "/marker-splice.html" => {
                        ("text/html; charset=utf-8", marker_splice_page("/marker-splice.css"))
                    }
                    "/marker-splice.css" => {
                        ("text/css; charset=utf-8", ".icon{display:none}".to_string())
                    }
                    "/thin-escalating.css" | "/placeholder.css" | "/interstitial.css" => {
                        ("text/css; charset=utf-8", ".hidden{display:none}".to_string())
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

    // (5) UnresolvedMarker: hiding an inline node splices its neighbours, so a
    // marker that straddled the hidden bytes becomes contiguous -> 1 fetch, skip.
    // Measured on the rev-2 binary (no A8 fix): the external-CSS page keeps
    // `MARKXER_TOKEN` and escalates (`skip=tier0-escalate`, `fetched=0`), while
    // its inline-hidden twin answers `tier0` with `MARKER_TOKEN` — the repair
    // exists, only the fetch was refused. Asserted on the extraction, not on
    // server-side CSS hits: an escalating page loads its own sheet, so a hit
    // count cannot tell the vis fetch apart from the page load.
    std::env::set_var("KYVELIX_TIER0_REQUIRE_MARKER", "MARKER_TOKEN");
    let url = format!("http://127.0.0.1:{port}/marker-splice.html");
    let nav = call(&mut ws, 14, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "navigate marker: {nav}");
    let st = wait_stats(&mut ws, &session, "/marker-splice.html").await;
    assert_eq!(st["reason"], serde_json::json!("sufficient"), "planned verdict: {st}");
    assert_eq!(
        st["skipped"],
        serde_json::json!(true),
        "(5) the spliced marker must skip after the fetch: {st}"
    );
    let text = extract_text(&mut ws, &session, 22).await;
    assert!(
        text.contains("MARKER_TOKEN"),
        "(5) the fetched sheet must splice the marker back together: {text}"
    );
    assert!(
        !text.contains("MARKXER_TOKEN"),
        "(5) the un-spliced marker survived, so the sheet was not applied: {text}"
    );
    std::env::remove_var("KYVELIX_TIER0_REQUIRE_MARKER");

    // (6) Over-cap, the github shape: three same-org sheets against the 2-sheet
    // default. Complete-or-nothing refuses the fetch, so the sheet-hidden text
    // stays in the reply and the record says why. This is the *documented*
    // residual (github's 219 words behind an over-cap asset CDN), pinned here
    // instead of only in prose.
    let url = format!("http://127.0.0.1:{port}/overcap.html");
    let css_before = css_requests(&seen);
    let nav = call(&mut ws, 15, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "navigate over-cap: {nav}");
    let st = wait_stats(&mut ws, &session, "/overcap.html").await;
    assert_eq!(
        st["skip"],
        serde_json::json!("same-org-over-cap"),
        "(6) more same-org sheets than the cap: the record must name the cap: {st}"
    );
    assert_eq!(
        css_requests(&seen),
        css_before,
        "(6) the fetch is refused under the cap, so no sheet may be requested: {st}"
    );
    let text = extract_text(&mut ws, &session, 23).await;
    assert!(
        text.contains("OVERCAP_HIDDEN_TOKEN"),
        "(6) with no fetch the sheet-hidden text stays in the reply: {text}"
    );

    // (7) The lever that the residual depends on is the cap itself: at
    // `KYVELIX_VIS_CSS_MAX=3` the same page's whole cascade is readable, so the
    // fetch happens, the plan applies and the hidden token drops. This is what
    // makes (6) a default-setting consequence rather than a dead end. Served at
    // its own path so the stats poll cannot return (6)'s record for this URL.
    std::env::set_var("KYVELIX_VIS_CSS_MAX", "3");
    let url = format!("http://127.0.0.1:{port}/overcap3.html");
    let nav = call(&mut ws, 16, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "navigate over-cap at cap 3: {nav}");
    let st = wait_stats(&mut ws, &session, "/overcap3.html").await;
    assert!(
        st["skip"].is_null(),
        "(7) at a cap that covers the cascade no skip is recorded: {st}"
    );
    for sheet in ["/cap1.css", "/cap2.css", "/cap3.css"] {
        assert!(
            hits(&seen, sheet) >= 1,
            "(7) every same-org sheet must be fetched at cap 3 ({sheet}): {st}"
        );
    }
    let text = extract_text(&mut ws, &session, 24).await;
    assert!(
        !text.contains("OVERCAP_HIDDEN_TOKEN"),
        "(7) the fetched cascade hides the token: {text}"
    );
    std::env::remove_var("KYVELIX_VIS_CSS_MAX");

    for (k, val) in saved {
        match val {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
}
