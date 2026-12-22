//! KYVELIX-W512A: native-DOM fallback safety tests.
//!
//! The native attempt must fail closed on any unsupported access (including
//! script-thrown `__kyNativeUnsupported` propagated through the W500A host
//! error envelope) and retry the legacy JS shim load in a FRESH realm — never
//! replaying a partially executed page in the same realm (no duplicate side
//! effects, no leaked timers/globals from the discarded attempt).

use std::sync::Arc;
use std::time::Duration;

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

async fn open_page(ws_url: &str) -> (tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>, String) {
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

async fn nav_data(ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>, session: &str, id: i64, html: &str) {
    let url = format!("data:text/html,{}", pct(html));
    let nav = call(ws, id, "Page.navigate", serde_json::json!({ "url": url }), Some(session)).await;
    assert!(nav.get("error").is_none(), "Page.navigate error: {nav}");
}

#[tokio::test]
async fn w512a_fallback_after_side_effects_discards_realm() {
    let saved = save_env(&["KYVELIX_EXTRACTION_MODE", "KYVELIX_NATIVE_DOM"]);
    std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");
    std::env::set_var("KYVELIX_NATIVE_DOM", "1");
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;

    // Script increments a global, schedules a timer, then hits an unsupported
    // API (document.write). The native attempt must be discarded and the
    // legacy shim must run the script exactly ONCE in a fresh realm.
    let page = r#"<!doctype html><html><body><div id="x">hi</div>
<script>
window.__count = (window.__count || 0) + 1;
setTimeout(function(){ window.__timer = (window.__timer || 0) + 1; }, 0);
document.write('<span id="wrote">W</span>');
window.__after = (window.__after || 0) + 1;
</script></body></html>"#;
    nav_data(&mut ws, &session, 5, page).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    let v = eval_value(
        &mut ws,
        &session,
        6,
        "(function(){return JSON.stringify({count: window.__count, after: window.__after, timer: window.__timer || 0, wrote: !!document.getElementById('wrote'), body: document.body ? document.body.innerHTML.length : -1});})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["count"], serde_json::json!(1), "script must run once (no same-realm replay): {out}");
    assert_eq!(out["after"], serde_json::json!(1), "post-unsupported code must run once in legacy realm: {out}");
    assert_eq!(out["timer"], serde_json::json!(1), "timer from discarded realm must not fire: {out}");
    assert_eq!(out["wrote"], serde_json::json!(true), "legacy document.write must run: {out}");
    restore_env(saved);
}

#[tokio::test]
async fn w512a_fallback_on_fetch_and_xhr() {
    let saved = save_env(&["KYVELIX_EXTRACTION_MODE", "KYVELIX_NATIVE_DOM"]);
    std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");
    std::env::set_var("KYVELIX_NATIVE_DOM", "1");
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;

    let page = r#"<!doctype html><html><body>
<script>
window.__n = (window.__n || 0) + 1;
try { fetch('data:text/plain,ok'); } catch (e) {}
window.__fetchSeen = (typeof fetch === 'function');
try { var x = new XMLHttpRequest(); x.open('GET', 'data:text/plain,ok'); } catch (e) {}
window.__xhrSeen = (typeof XMLHttpRequest === 'function');
</script></body></html>"#;
    nav_data(&mut ws, &session, 5, page).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    let v = eval_value(
        &mut ws,
        &session,
        6,
        "(function(){return JSON.stringify({n: window.__n, fetchSeen: window.__fetchSeen, xhrSeen: window.__xhrSeen});})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["n"], serde_json::json!(1), "script must run once: {out}");
    assert_eq!(out["fetchSeen"], serde_json::json!(true), "legacy fetch must be present: {out}");
    assert_eq!(out["xhrSeen"], serde_json::json!(true), "legacy XHR must be present: {out}");
    restore_env(saved);
}

#[tokio::test]
async fn w512a_fallback_on_module_import() {
    let saved = save_env(&["KYVELIX_EXTRACTION_MODE", "KYVELIX_NATIVE_DOM"]);
    std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");
    std::env::set_var("KYVELIX_NATIVE_DOM", "1");
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;

    let page = r#"<!doctype html><html><body>
<script type="module">import x from './nope.js'; window.__mod = 1;</script>
<script>window.__classic = (window.__classic || 0) + 1;</script>
</body></html>"#;
    nav_data(&mut ws, &session, 5, page).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    let v = eval_value(
        &mut ws,
        &session,
        6,
        "(function(){return JSON.stringify({classic: window.__classic || 0, body: !!document.body});})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["classic"], serde_json::json!(1), "classic script must run once after module fallback: {out}");
    assert_eq!(out["body"], serde_json::json!(true), "document must exist: {out}");
    restore_env(saved);
}

#[tokio::test]
async fn w512a_fallback_on_unsupported_dom_and_journal() {
    let saved = save_env(&["KYVELIX_EXTRACTION_MODE", "KYVELIX_NATIVE_DOM"]);
    std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");
    std::env::set_var("KYVELIX_NATIVE_DOM", "1");
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;

    // cloneNode is unsupported in native mode; the legacy shim supports it.
    // The appendChild before it must not be duplicated by a same-realm replay.
    let page = r#"<!doctype html><html><body><div id="root"></div>
<script>
window.__runs = (window.__runs || 0) + 1;
var d = document.createElement('div');
d.id = 'added';
document.getElementById('root').appendChild(d);
var c = d.cloneNode(true);
c.id = 'cloned';
document.getElementById('root').appendChild(c);
</script></body></html>"#;
    nav_data(&mut ws, &session, 5, page).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    let v = eval_value(
        &mut ws,
        &session,
        6,
        "(function(){return JSON.stringify({runs: window.__runs, added: document.querySelectorAll('#added').length, cloned: document.querySelectorAll('#cloned').length});})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["runs"], serde_json::json!(1), "script must run once: {out}");
    assert_eq!(out["added"], serde_json::json!(1), "appendChild must not duplicate: {out}");
    assert_eq!(out["cloned"], serde_json::json!(1), "legacy cloneNode must run: {out}");
    restore_env(saved);
}

#[tokio::test]
async fn w512a_fallback_then_renavigation() {
    let saved = save_env(&["KYVELIX_EXTRACTION_MODE", "KYVELIX_NATIVE_DOM"]);
    std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");
    std::env::set_var("KYVELIX_NATIVE_DOM", "1");
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;

    let fallback_page = r#"<!doctype html><html><body><script>window.__a = (window.__a || 0) + 1; document.write('x');</script></body></html>"#;
    nav_data(&mut ws, &session, 5, fallback_page).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    let v = eval_value(&mut ws, &session, 6, "String(window.__a)").await;
    assert_eq!(v, serde_json::json!("1"), "first page runs once");

    // Second navigation: a clean native-DOM page must still work after a
    // fallback discarded the previous realm.
    let native_page = r#"<!doctype html><html><body><div id="ok">OK</div><script>window.__b = (window.__b || 0) + 1; document.getElementById('ok').setAttribute('data-x','1');</script></body></html>"#;
    nav_data(&mut ws, &session, 7, native_page).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    let v = eval_value(
        &mut ws,
        &session,
        8,
        "(function(){return JSON.stringify({b: window.__b || 0, x: document.getElementById('ok') ? document.getElementById('ok').getAttribute('data-x') : null});})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["b"], serde_json::json!(1), "second page script runs once: {out}");
    assert_eq!(out["x"], serde_json::json!("1"), "second page native DOM works: {out}");
    restore_env(saved);
}
