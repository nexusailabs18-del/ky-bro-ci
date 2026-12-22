//! KYVELIX-W537A: residual cdp P0/P1 regression tests.
//!
//! * StorState must not retain an Arc<Document> (exclusive native DOM ops +
//!   single-dispatch journal drain stay fast after any Storage.* call).
//! * computed-style caches keyed by (doc generation, mutation epoch) and
//!   invalidated by JS mutations.
//! * a page script catching an unsupported host-fn error still falls back.
//! * non-JS <script type> blocks are not executed.
//! * fragment appendChild, style/dataset setters, computed-style named props.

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

#[tokio::test]
async fn w537a_storage_call_does_not_pin_document_arc() {
    let saved = enable_native();
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;

    let page = r#"<!doctype html><html><body><div id="root"></div>
<script>window.__ok = 1;</script></body></html>"#;
    nav_data(&mut ws, &session, 5, page).await;
    tokio::time::sleep(Duration::from_millis(60)).await;

    // Any Storage-domain / DOMSnapshot / AX / CSS call used to clone the
    // Document Arc into StorState, breaking all later exclusive native ops.
    let stor = call(&mut ws, 6, "DOMStorage.enable", serde_json::json!({}), Some(&session)).await;
    assert!(stor.get("error").is_none(), "DOMStorage.enable error: {stor}");

    // Exclusive ops (createElement / innerHTML / appendChild) + a DOM read.
    let v = eval_value(
        &mut ws,
        &session,
        7,
        "(function(){var d=document.createElement('div');d.id='made';d.innerHTML='<b>hi</b>';document.getElementById('root').appendChild(d);return JSON.stringify({html:document.getElementById('root').innerHTML, ok:window.__ok});})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["ok"], serde_json::json!(1), "page script ran: {out}");
    assert!(
        out["html"].as_str().unwrap_or("").contains("<b>hi</b>"),
        "exclusive native ops must work after Storage call: {out}"
    );

    // DOM read latency must not hit the old ~180 ms SharedDocument retry loop.
    let t0 = Instant::now();
    let doc = call(&mut ws, 8, "DOM.getDocument", serde_json::json!({}), Some(&session)).await;
    let dt = t0.elapsed();
    assert!(doc.get("error").is_none(), "DOM.getDocument error: {doc}");
    assert!(
        dt < Duration::from_millis(120),
        "DOM read after Storage call stalled: {:?}",
        dt
    );

    // Non-native-exclusive journal drain still succeeded (nodes visible).
    let v = eval_value(
        &mut ws,
        &session,
        9,
        "(function(){return String(document.getElementById('made') ? document.getElementById('made').textContent : 'MISSING');})()",
    )
    .await;
    assert_eq!(v, serde_json::json!("hi"), "created node visible after DOM read");
    restore_env(saved);
}

#[tokio::test]
async fn w537a_computed_style_cache_invalidated_on_nav_and_mutation() {
    let saved = enable_native();
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;

    let page1 = r#"<!doctype html><html><head><style>#a{color:red}</style></head><body><div id="a">A</div></body></html>"#;
    nav_data(&mut ws, &session, 5, page1).await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    let c1 = eval_value(&mut ws, &session, 6, "getComputedStyle(document.getElementById('a')).color").await;
    assert_eq!(c1, serde_json::json!("rgb(255, 0, 0)"), "page1 color red");

    // New document has mutation_epoch 0 too — a cache keyed only by epoch
    // returned the previous page's style table.
    let page2 = r#"<!doctype html><html><head><style>#a{color:blue}</style></head><body><div id="a">A</div></body></html>"#;
    nav_data(&mut ws, &session, 7, page2).await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    let c2 = eval_value(&mut ws, &session, 8, "getComputedStyle(document.getElementById('a')).color").await;
    assert_eq!(c2, serde_json::json!("rgb(0, 0, 255)"), "page2 must not reuse page1 computed style");

    // JS csCache must be cleared on mutation (inline style setter).
    let c3 = eval_value(
        &mut ws,
        &session,
        9,
        "(function(){var a=document.getElementById('a');a.style.color='green';return getComputedStyle(a).color;})()",
    )
    .await;
    assert_eq!(c3, serde_json::json!("rgb(0, 128, 0)"), "computed style refreshed after style mutation");
    restore_env(saved);
}

#[tokio::test]
async fn w537a_caught_unsupported_in_page_falls_back() {
    let saved = enable_native();
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;

    // document.write is unsupported in native mode; the page catches the
    // host-fn error itself. The native attempt must still fail closed and
    // discard the realm rather than continuing half-native.
    let page = r#"<!doctype html><html><body>
<script>
try { document.write('<span id="wrote">W</span>'); } catch (e) { window.__caught = 1; }
window.__after = (window.__after || 0) + 1;
</script></body></html>"#;
    nav_data(&mut ws, &session, 5, page).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    let v = eval_value(
        &mut ws,
        &session,
        6,
        "(function(){return JSON.stringify({after: window.__after || 0, wrote: !!document.getElementById('wrote'), active: !!(globalThis[Symbol.for('kyvelix.internal')]||{}).__kyNativeDomActive});})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["after"], serde_json::json!(1), "script runs once in fresh realm: {out}");
    assert_eq!(out["wrote"], serde_json::json!(true), "legacy document.write ran: {out}");
    assert_eq!(out["active"], serde_json::json!(false), "native mode discarded: {out}");
    restore_env(saved);
}

#[tokio::test]
async fn w537a_non_js_script_types_not_executed() {
    let saved = enable_native();
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;

    let page = r#"<!doctype html><html><body>
<script type="text/template">window.__tpl = 1;</script>
<script type="application/json">{"a":1}</script>
<script type="text/javascript">window.__js = 1;</script>
</body></html>"#;
    nav_data(&mut ws, &session, 5, page).await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    let v = eval_value(
        &mut ws,
        &session,
        6,
        "(function(){var I=globalThis[Symbol.for('kyvelix.internal')]||{};return JSON.stringify({tpl: typeof window.__tpl, js: window.__js || 0, native: !!I.__kyNativeDomActive});})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["native"], serde_json::json!(true), "native mode active: {out}");
    assert_eq!(out["js"], serde_json::json!(1), "classic JS executed: {out}");
    assert_eq!(out["tpl"], serde_json::json!("undefined"), "text/template must not execute: {out}");
    restore_env(saved);
}

#[tokio::test]
async fn w537a_fragment_style_dataset_and_computed_props() {
    let saved = enable_native();
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;

    let page = r#"<!doctype html><html><body><div id="root" style="color: red; opacity: 0.5"></div>
<script>
try {
var root = document.getElementById('root');
var frag = document.createDocumentFragment();
var a = document.createElement('span'); a.className = 'c1'; frag.appendChild(a);
var b = document.createElement('span'); b.className = 'c2'; frag.appendChild(b);
root.appendChild(frag);
root.style.color = 'blue';
root.dataset.fooBar = '7';
var cs = getComputedStyle(root);
window.__res = JSON.stringify({
  kids: root.children.length,
  fragKids: frag.childNodes.length,
  colorAttr: root.getAttribute('style'),
  data: root.dataset.fooBar,
  dataAttr: root.getAttribute('data-foo-bar'),
  csColor: cs.color,
  csOpacity: cs.opacity,
  csPos: cs.position,
  csDisplay: cs.display
});
} catch (e) { window.__res = JSON.stringify({err: String(e && e.stack || e)}); }
</script></body></html>"#;
    nav_data(&mut ws, &session, 5, page).await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    let v = eval_value(&mut ws, &session, 6, "window.__res || '{}'").await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["kids"], serde_json::json!(2), "fragment children appended: {out}");
    assert_eq!(out["fragKids"], serde_json::json!(0), "fragment emptied: {out}");
    assert!(
        out["colorAttr"].as_str().unwrap_or("").contains("blue"),
        "style property setter updated inline style: {out}"
    );
    assert_eq!(out["data"], serde_json::json!("7"), "dataset setter: {out}");
    assert_eq!(out["dataAttr"], serde_json::json!("7"), "data-* attribute set: {out}");
    assert_eq!(out["csColor"], serde_json::json!("blue"), "computed style color prop: {out}");
    assert_eq!(out["csOpacity"], serde_json::json!("0.5"), "computed style opacity prop: {out}");
    assert_eq!(out["csDisplay"], serde_json::json!("block"), "computed style display prop: {out}");
    restore_env(saved);
}
