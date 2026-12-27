//! KYVELIX-WKA143 — the last two content-integrity gaps, pinned.
//!
//! WKA137's read-only audit of WKA126 found three decision points that were
//! inline expressions rather than properties, plus one cookie defect:
//!
//! * **gap 4** — a page whose FRAME documents were skipped by the frame budget
//!   (`W723A` `frameDocumentsSkipped`) never entered `partial`, and the
//!   `Kyvelix.textFirst` event twin computed the flag separately from the
//!   record, so a skipped+deadline target reported `partial:true` on the event
//!   and `partial:false` on the record. Both now come from ONE pure decision
//!   (`native_fastpath::stop_is_partial` / `stop_reason_for`) — pinned here.
//! * **gap 5** — a reply whose lane did not run (supplied `html`), or whose
//!   parameters are non-canonical (`only_visible:false`, …) must still say why
//!   the lane stopped, and a tier-0 skip must say which text it served
//!   (`text_source:"frozen"`), so no shipped record is stop-less.
//! * **WKA125 P1-20 second half** — `dispatch.rs`'s response-cookie rebuild
//!   dropped `Expires`/`Max-Age`, so a **page-set** cookie reached the jar as a
//!   SESSION cookie (fixture `/ok200max`: both attributes exported
//!   `session:true`). The rebuild now re-emits `Expires`, so the absolute
//!   expiry survives jar → `Network.getAllCookies` → `Network.setCookies` →
//!   fresh engine, while a genuine session cookie stays session.
//!
//! Env is process-global; the workspace rule is `--test-threads=1`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cdp::server::CdpServer;
use jsrt::backends::quickjs::QuickJsEngine;
use jsrt::engine::JsEngine;
use kyvelix_core::browser::BrowserImpl;
use kyvelix_core::event_bus::EventBus;
use kyvelix_core::scheduler::Scheduler;

// ---------------------------------------------------------------------------
// gap 4 — the stop flag/reason contract (pure)
// ---------------------------------------------------------------------------

#[test]
fn wka143_gap4_frames_skipped_is_partial_and_agrees_with_its_reason() {
    use cdp::native_fastpath::{stop_is_partial, stop_reason_for};
    // A skipped FRAME document leaves part of the document unloaded even when
    // the main realm reached quiescence (WKA137 gap 4).
    assert!(stop_is_partial(false, false, false, 3, true, true));
    assert_eq!(stop_reason_for(false, false, false, 3, true, true), "incomplete");
    // No frames skipped + quiesced ⇒ complete, on BOTH surfaces.
    assert!(!stop_is_partial(false, false, false, 0, true, true));
    assert_eq!(stop_reason_for(false, false, false, 0, true, true), "quiescence");
    // Every script ran, drain disabled ⇒ complete.
    assert!(!stop_is_partial(false, false, false, 0, false, false));
    assert_eq!(stop_reason_for(false, false, false, 0, false, false), "scripts-exhausted");
}

#[test]
fn wka143_gap4_tier0_skip_is_never_partial_even_with_a_deadline() {
    use cdp::native_fastpath::{stop_is_partial, stop_reason_for};
    // The WKA137 §3 divergence: a skipped+deadline target must answer
    // `partial:false` + `tier0` on EVERY surface (the skip promised the pre-JS
    // text is the product), never `partial:true` on one and `false` on another.
    assert!(!stop_is_partial(true, false, true, 2, true, false));
    assert_eq!(stop_reason_for(true, false, true, 2, true, false), "tier0");
}

#[test]
fn wka143_gap4_cut_lanes_are_partial_and_carry_their_reason() {
    use cdp::native_fastpath::{stop_is_partial, stop_reason_for};
    for (plateau, deadline, ran, quiesced, want) in [
        (true, false, true, false, "plateau"),
        (false, true, true, false, "deadline"),
        (false, false, true, false, "incomplete"),
    ] {
        assert!(
            stop_is_partial(false, plateau, deadline, 0, ran, quiesced),
            "a cut lane must be partial: plateau={plateau} deadline={deadline}"
        );
        assert_eq!(stop_reason_for(false, plateau, deadline, 0, ran, quiesced), want);
    }
}

// ---------------------------------------------------------------------------
// gap 2 — `serve_live` must fail closed on a partial hydration, at the
// FUNCTION level (so no second caller can re-open the `live > frozen` hole)
// ---------------------------------------------------------------------------

#[test]
fn wka143_gap2_serve_live_returns_false_for_partial_longer_live() {
    use cdp::native_fastpath::serve_live;
    let frozen = "a".repeat(1_000);
    let live = "b".repeat(5_000);
    // WKA131's bbc shape: 13,992 live chars vs 13,863 frozen on a deadline cut.
    assert!(!serve_live(&frozen, &live, true), "partial ⇒ keep the frozen tier-0 text");
    assert!(serve_live(&frozen, &live, false), "complete ⇒ the longer live text wins");
}

// ---------------------------------------------------------------------------
// e2e harness (copied from W691A: the real CdpServer + QuickJS, loopback
// fixture, bounded waits so a hung command FAILS instead of stalling the suite)
// ---------------------------------------------------------------------------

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
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let msg = tokio::time::timeout(left, ws.next())
            .await
            .unwrap_or_else(|_| panic!("{method} timed out after 30 s"))
            .expect("ws closed")
            .expect("ws error");
        let txt = match msg {
            tungstenite::Message::Text(t) => t,
            _ => continue,
        };
        let v: serde_json::Value = serde_json::from_str(&txt).expect("json");
        if v.get("id").and_then(|i| i.as_i64()) == Some(id) {
            return v;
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

/// A static article page long enough to satisfy the tier-0 sufficiency gate
/// (`KYVELIX_TIER0_MIN_CHARS` = 200), so the document SKIPS page JS — the lane
/// whose reply must be self-describing (`stop_reason:"tier0"`,
/// `text_source:"frozen"`, `partial:false`).
fn article_body() -> String {
    let mut s = String::new();
    for i in 0..40 {
        s.push_str(&format!(
            "<p>Paragraph {i} of the loopback article fixture: ordinary prose about clocks, \
             tools and the passing of time.</p>"
        ));
    }
    s
}

/// Serves the article page. `/` sets BOTH cookie shapes:
///  * `persist=1; Max-Age=31536000` — a page-set PERSISTENT cookie (WKA125's
///    `/ok200max` shape; the defect was that the jar stored it as session);
///  * `session=1` — no expiry, must stay session.
fn spawn_fixture() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(s) = stream else { break };
            std::thread::spawn(move || {
                let mut s = s;
                let head = read_head(&mut s);
                if head.is_empty() {
                    return; // preconnect / probe socket
                }
                let body = format!(
                    "<!doctype html><html><head><title>Fixture article</title></head><body>\
                     <h1>Fixture article</h1>{}</body></html>",
                    article_body()
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
                     Set-Cookie: persist=1; Max-Age=31536000; Path=/\r\n\
                     Set-Cookie: expires34=1; Expires=Sun, 01 Jan 2034 12:00:00 GMT; Path=/\r\n\
                     Set-Cookie: session=1; Path=/\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            });
        }
    });
    port
}

async fn new_session(ws_url: &str) -> (tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>, String) {
    let (mut ws, _resp) = tokio_tungstenite::connect_async(ws_url).await.unwrap();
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
    (ws, session)
}

// ---------------------------------------------------------------------------
// WKA125 P1-20 second half — a PAGE-SET cookie keeps its expiry
// ---------------------------------------------------------------------------

#[tokio::test]
async fn wka143_page_set_cookie_keeps_expiry_through_jar_and_restart() {
    let fixture = spawn_fixture();
    let ws_url = start_server().await;
    let (mut ws, session) = new_session(&ws_url).await;

    let url = format!("http://127.0.0.1:{fixture}/article");
    let nav = call(&mut ws, 10, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "Page.navigate error: {nav}");

    // Wait for the document to commit (the fixture is static; no JS to wait for).
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut text = String::new();
    let mut id = 100;
    while Instant::now() < deadline {
        id += 1;
        text = eval_text(&mut ws, &session, id, "(document.body && document.body.textContent) || ''").await;
        if text.contains("Paragraph 0") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(text.contains("Paragraph 0"), "fixture must commit (got {text:?})");

    // NOTE: the jar is per-TARGET (`net_states[target_id]`), and the page's
    // response cookies are merged into the PAGE target's jar — so the export
    // must be asked on the page session, not the browser one.
    let got = call(
        &mut ws,
        11,
        "Network.getAllCookies",
        serde_json::json!({}),
        Some(&session),
    )
    .await;
    let arr = got["result"]["cookies"].as_array().cloned().unwrap_or_default();
    let find = |name: &str| {
        arr.iter()
            .find(|c| c["name"].as_str() == Some(name))
            .cloned()
            .unwrap_or_else(|| panic!("cookie {name} missing from {arr:?}"))
    };
    let persist = find("persist");
    let expires34 = find("expires34");
    let session_cookie = find("session");
    // THE FIX: the page's `Max-Age`/`Expires` reached the jar, so the export
    // carries an ABSOLUTE expiry and the cookie is not a session cookie.
    assert_eq!(
        persist["session"].as_bool(),
        Some(false),
        "a page-set `Max-Age` cookie must not be a session cookie: {persist}"
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let exp = persist["expires"].as_f64().expect("expiry exported");
    assert!(
        (exp - (now + 31536000.0)).abs() < 120.0,
        "`Max-Age=31536000` must land one year out (now {now:.0}), got {exp}"
    );
    // An explicit `Expires=` attribute must be carried through VERBATIM.
    assert_eq!(
        expires34["session"].as_bool(),
        Some(false),
        "a page-set `Expires` cookie must not be a session cookie: {expires34}"
    );
    assert_eq!(
        expires34["expires"].as_f64(),
        Some(2019729600.0),
        "2034-01-01T12:00:00Z must survive as the absolute epoch: {expires34}"
    );
    // The genuinely session cookie stays session.
    assert_eq!(
        session_cookie["session"].as_bool(),
        Some(true),
        "a cookie with no expiry must stay a session cookie: {session_cookie}"
    );
    assert!(
        session_cookie["expires"].is_null(),
        "a session cookie must export `expires:null`, got {session_cookie}"
    );

    // The CLI's exact restart path: export → `Network.setCookies` on a FRESH
    // engine → re-export. The expiry must survive verbatim.
    let seed: Vec<serde_json::Value> = arr
        .iter()
        .map(|c| {
            let mut o = c.clone();
            o["domain"] = serde_json::json!("127.0.0.1");
            o
        })
        .collect();
    drop(ws);

    let ws_url2 = start_server().await;
    let (mut ws2, session2) = new_session(&ws_url2).await;
    let set = call(
        &mut ws2,
        20,
        "Network.setCookies",
        serde_json::json!({ "cookies": seed }),
        Some(&session2),
    )
    .await;
    assert!(set.get("error").is_none(), "Network.setCookies error: {set}");
    let again = call(
        &mut ws2,
        21,
        "Network.getAllCookies",
        serde_json::json!({}),
        Some(&session2),
    )
    .await;
    let arr2 = again["result"]["cookies"].as_array().cloned().unwrap_or_default();
    let persist2 = arr2
        .iter()
        .find(|c| c["name"].as_str() == Some("persist"))
        .cloned()
        .unwrap_or_else(|| panic!("persist cookie lost on restart: {arr2:?}"));
    assert_eq!(
        persist2["session"].as_bool(),
        Some(false),
        "the persistent cookie must still be persistent after the restart: {persist2}"
    );
    assert_eq!(
        persist2["expires"].as_f64(),
        Some(exp),
        "the absolute expiry must survive export → setCookies → jar: {persist2}"
    );
    let expires34b = arr2
        .iter()
        .find(|c| c["name"].as_str() == Some("expires34"))
        .cloned()
        .unwrap_or_else(|| panic!("expires34 cookie lost on restart: {arr2:?}"));
    assert_eq!(
        expires34b["expires"].as_f64(),
        Some(2019729600.0),
        "the explicit `Expires` must survive export → setCookies → jar: {expires34b}"
    );
    let session2 = arr2
        .iter()
        .find(|c| c["name"].as_str() == Some("session"))
        .cloned()
        .unwrap_or_else(|| panic!("session cookie lost on restart: {arr2:?}"));
    assert_eq!(
        session2["session"].as_bool(),
        Some(true),
        "the session cookie must stay session after the restart: {session2}"
    );
}

// ---------------------------------------------------------------------------
// gap 5 — every reply says why its lane stopped, and a skip says what it served
// ---------------------------------------------------------------------------

#[tokio::test]
async fn wka143_gap5_supplied_html_reply_is_not_stop_less() {
    let ws_url = start_server().await;
    let (mut ws, _session) = new_session(&ws_url).await;
    let html = format!("<html><body><h1>Supplied</h1>{}</body></html>", article_body());
    let v = call(
        &mut ws,
        30,
        "Kyvelix.extract",
        serde_json::json!({ "html": html }),
        None,
    )
    .await;
    let r = &v["result"];
    assert_eq!(r["stop_reason"].as_str(), Some("html-input"), "reply: {v}");
    assert_eq!(r["partial"].as_bool(), Some(false), "reply: {v}");
    assert_eq!(r["text_source"].as_str(), Some("live"), "reply: {v}");
    assert!(r["live_chars"].as_u64().unwrap_or(0) > 200, "reply: {v}");
}

#[tokio::test]
async fn wka143_gap5_skip_lane_reply_names_its_source_and_noncanonical_still_stops() {
    let fixture = spawn_fixture();
    let ws_url = start_server().await;
    let (mut ws, session) = new_session(&ws_url).await;
    let url = format!("http://127.0.0.1:{fixture}/article");
    let nav = call(&mut ws, 40, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "Page.navigate error: {nav}");
    // Poll `Kyvelix.ready` exactly like the CLI does, then extract.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut id = 200;
    while Instant::now() < deadline {
        id += 1;
        let r = call(&mut ws, id, "Kyvelix.ready", serde_json::json!({}), Some(&session)).await;
        if r["result"]["ready"].as_bool() == Some(true) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let ready = call(&mut ws, 300, "Kyvelix.ready", serde_json::json!({}), Some(&session)).await;
    let rr = &ready["result"];
    assert!(rr.get("stop_reason").is_some(), "Kyvelix.ready must carry the stop: {ready}");
    assert!(
        rr["partial"].is_boolean(),
        "Kyvelix.ready must carry a boolean `partial`: {ready}"
    );
    // GAP E: the skip flag is its own key, and the two must AGREE — a tier-0
    // skip is complete by decision, never partial (this is the divergence
    // WKA133 flagged: `partial:true` here, `partial:false` in the extract).
    assert!(
        rr["skipped"].is_boolean(),
        "Kyvelix.ready must carry the `skipped` flag: {ready}"
    );
    if rr["stop_reason"].as_str() == Some("tier0") {
        assert_eq!(rr["skipped"].as_bool(), Some(true), "{ready}");
        assert_eq!(rr["partial"].as_bool(), Some(false), "a tier-0 skip is not partial: {ready}");
        assert_eq!(rr["text_source"].as_str(), Some("frozen"), "{ready}");
    }

    let ex = call(&mut ws, 301, "Kyvelix.extract", serde_json::json!({}), Some(&session)).await;
    let er = &ex["result"];
    assert!(er.get("stop_reason").is_some(), "extract must carry the stop: {ex}");
    assert!(er["partial"].is_boolean(), "extract must carry `partial`: {ex}");
    // gap 5: the reply names the lane that served it (a tier-0 skip ⇒ frozen).
    assert!(er.get("text_source").is_some(), "extract must name its source: {ex}");
    if er["stop_reason"].as_str() == Some("tier0") {
        assert_eq!(er["text_source"].as_str(), Some("frozen"), "{ex}");
        assert_eq!(er["partial"].as_bool(), Some(false), "{ex}");
    }
    // The polled path and the product path must agree on the flag (GAP E).
    assert_eq!(
        er["partial"].as_bool(),
        rr["partial"].as_bool(),
        "ready and extract must agree on `partial`: ready={ready} extract={ex}"
    );

    // gap 5: a NON-CANONICAL reply skips the freeze by design but must still
    // say why the lane stopped.
    let nc = call(
        &mut ws,
        302,
        "Kyvelix.extract",
        serde_json::json!({ "only_visible": false }),
        Some(&session),
    )
    .await;
    let ncr = &nc["result"];
    assert!(ncr.get("stop_reason").is_some(), "non-canonical reply must carry the stop: {nc}");
    assert!(ncr.get("partial").is_some(), "non-canonical reply must carry `partial`: {nc}");
}
