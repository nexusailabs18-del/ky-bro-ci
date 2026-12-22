//! KYVELIX-W549A: native-DOM surface/perf/retention regressions.
//!
//! * modern feature-detection surface (document.all/documentMode,
//!   contentEditable, correspondingUseElement) does not force legacy fallback;
//! * element matcher/closest + first/last element child + childElementCount
//!   use the native host fns and return correct values;
//! * the single prelude event path (duplicate Rust listener bridge removed)
//!   dispatches and removes listeners on native wrappers.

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

fn enable_native() -> Vec<(String, Option<String>)> {
    let saved = save_env(&["KYVELIX_EXTRACTION_MODE", "KYVELIX_NATIVE_DOM"]);
    std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");
    std::env::set_var("KYVELIX_NATIVE_DOM", "1");
    saved
}

// KYVELIX-W567A: both tests mutate process env; serialize them even if the
// suite is ever run without --test-threads=1.
static ENV_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn w549a_native_feature_surface_and_selector_ops() {
    let _serial = ENV_SERIAL.lock().await;
    let saved = enable_native();
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;
    let page = r#"<!doctype html><html><body>
<div id="root" class="box"><span class="a">t</span><b class="b">u</b></div>
<script>
var root = document.getElementById('root');
var span = root.firstElementChild;
window.__res = JSON.stringify({
  all: typeof document.all,
  allFalsy: !document.all,
  mode: document.documentMode,
  useEl: document.correspondingUseElement,
  ce: root.contentEditable,
  matches: span.matches('.a'),
  closest: span.closest('.box') === root,
  first: span.tagName,
  last: root.lastElementChild.tagName,
  count: root.childElementCount,
  ceSet: (root.contentEditable = 'true', root.getAttribute('contenteditable'))
});
var ad = document.createElement('div');
ad.setAttribute('a', '1'); ad.setAttribute('b', '2');
var am = ad.attributes, seen = [], guard = 0;
while (am.length && guard++ < 8) { seen.push(am[0].name); ad.removeAttributeNode(am[0]); }
window.__attrLoop = seen.join(',') + '|' + am.length;
</script></body></html>"#;
    nav_data(&mut ws, &session, 5, page).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    let v = eval_value(
        &mut ws,
        &session,
        6,
        "(function(){var I=globalThis[Symbol.for('kyvelix.internal')]||{};var r=JSON.parse(window.__res||'{}');r.native=!!I.__kyNativeDomActive;r.attrLoop=window.__attrLoop;return JSON.stringify(r);})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["native"], serde_json::json!(true), "native mode active: {out}");
    assert_eq!(out["all"], serde_json::json!("undefined"), "document.all typeof: {out}");
    assert_eq!(out["allFalsy"], serde_json::json!(true), "document.all falsy: {out}");
    assert_eq!(out["matches"], serde_json::json!(true), "matches: {out}");
    assert_eq!(out["closest"], serde_json::json!(true), "closest: {out}");
    assert_eq!(out["first"], serde_json::json!("SPAN"), "firstElementChild: {out}");
    assert_eq!(out["last"], serde_json::json!("B"), "lastElementChild: {out}");
    assert_eq!(out["count"], serde_json::json!(2), "childElementCount: {out}");
    assert_eq!(out["ceSet"], serde_json::json!("true"), "contentEditable setter: {out}");
    assert_eq!(out["attrLoop"], serde_json::json!("a,b|0"), "live attributes removal: {out}");

    // Post-load expando property round-trip (object semantics, no throw).
    let v = eval_value(
        &mut ws,
        &session,
        7,
        "(function(){var d=document.getElementById('root');d.__expando=41;return JSON.stringify({v:d.__expando+1,missing:typeof d.__notAnApi});})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["v"], serde_json::json!(42), "expando set/get: {out}");
    assert_eq!(out["missing"], serde_json::json!("undefined"), "post-load unknown get: {out}");
    restore_env(saved);
}

#[tokio::test]
async fn w549a_native_prelude_event_path() {
    let _serial = ENV_SERIAL.lock().await;
    let saved = enable_native();
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;
    let page = r#"<!doctype html><html><body><button id="b">x</button>
<script>
window.__hits = 0;
var b = document.getElementById('b');
function onPing() { window.__hits++; }
b.addEventListener('ping', onPing);
b.dispatchEvent(new Event('ping'));
b.removeEventListener('ping', onPing);
b.dispatchEvent(new Event('ping'));
</script></body></html>"#;
    nav_data(&mut ws, &session, 5, page).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    let v = eval_value(
        &mut ws,
        &session,
        6,
        "(function(){var I=globalThis[Symbol.for('kyvelix.internal')]||{};return JSON.stringify({hits:window.__hits||0, native:!!I.__kyNativeDomActive});})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["native"], serde_json::json!(true), "native mode active: {out}");
    assert_eq!(out["hits"], serde_json::json!(1), "listener fired once then removed: {out}");

    // Raw script content containing an unknown property read must still fall
    // back during load (fail-closed preserved).
    let page2 = r#"<!doctype html><html><body><script>
window.__r = (window.__r || 0) + 1;
var n = document.body.cloneNode(true);
window.__clone = !!n;
</script></body></html>"#;
    nav_data(&mut ws, &session, 7, page2).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    let v = eval_value(
        &mut ws,
        &session,
        8,
        "(function(){var I=globalThis[Symbol.for('kyvelix.internal')]||{};return JSON.stringify({runs:window.__r, clone:window.__clone, native:!!I.__kyNativeDomActive});})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["runs"], serde_json::json!(1), "script ran once: {out}");
    assert_eq!(out["native"], serde_json::json!(false), "unknown API during load falls back: {out}");
    restore_env(saved);
}
