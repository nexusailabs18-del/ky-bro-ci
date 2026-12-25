//! KYVELIX-WKA86 — CDP remote-object subtype for DOM nodes that are NOT
//! elements.
//!
//! Chrome reports `subtype: "node"` for **every** DOM node: Document
//! (nodeType 9) and DocumentFragment (11) included, not just elements (1).
//! Puppeteer depends on that: `Frame.#document()` is
//! `mainRealm().evaluateHandle(() => document)` and
//! `cdp/IsolatedWorld.createCdpHandle` only wraps the result in a
//! `CdpElementHandle` when `remoteObject.subtype === 'node'`. A plain
//! `CdpJSHandle` has no `$` / `$$` / `$eval` / `$$eval`, so the whole helper
//! family throws `document.$ is not a function` — which is exactly the
//! extraction+QuickJS puppeteer gate failure (29/35, six tests) that this
//! wave closes.
//!
//! The old engine-side test was `v.nodeType === 1` (element-only), so the
//! `document` handle came back WITHOUT a subtype while `document.body` had
//! one. These tests pin the Chrome-shaped contract and — just as important —
//! pin that the widening stayed **CDP-only**: `document.nodeType` must still
//! be 9 in the page realm and no Puppeteer console helpers may appear as
//! page globals (they are injected by Puppeteer into *its* Node-side wrapper,
//! never into the page; Chrome also answers `typeof document.$ ===
//! "undefined"`, so a page-side shim would be a fingerprint leak as well as
//! useless).

use std::sync::Arc;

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

/// Percent-encode every byte that is not unreserved (RFC 3986) so the HTML
/// survives as a `data:` URL payload (the engine percent-decodes it).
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
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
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

/// `Runtime.evaluate` an expression WITHOUT `returnByValue`, returning the
/// remote object itself (`type` / `subtype` / `objectId`).
async fn eval_remote<S>(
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
        serde_json::json!({ "expression": expr, "returnByValue": false, "awaitPromise": false }),
        Some(session),
    )
    .await;
    assert!(resp.get("error").is_none(), "Runtime.evaluate error for `{expr}`: {resp}");
    assert!(
        resp["result"]["exceptionDetails"].is_null(),
        "expression threw: `{expr}` => {resp}"
    );
    resp["result"]["result"].clone()
}

/// `Runtime.evaluate` with `returnByValue: true`, returning the JSON value.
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
    assert!(
        resp["result"]["exceptionDetails"].is_null(),
        "expression threw: `{expr}` => {resp}"
    );
    resp["result"]["result"]["value"].clone()
}

/// Boot a target, attach a flattened session, enable Runtime+Page, navigate to
/// `data_url`, and return the session id (command ids 6+ are free).
async fn attach_and_navigate<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>, data_url: &str) -> String
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let v = call(ws, 1, "Target.createTarget", serde_json::json!({ "url": "about:blank" }), None).await;
    let target_id = v["result"]["targetId"].as_str().expect("targetId").to_string();
    let v = call(
        ws,
        2,
        "Target.attachToTarget",
        serde_json::json!({ "targetId": target_id, "flatten": true }),
        None,
    )
    .await;
    let session = v["result"]["sessionId"].as_str().expect("sessionId").to_string();
    let _ = call(ws, 3, "Runtime.enable", serde_json::json!({}), Some(&session)).await;
    let _ = call(ws, 4, "Page.enable", serde_json::json!({}), Some(&session)).await;
    let nav = call(ws, 5, "Page.navigate", serde_json::json!({ "url": data_url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "Page.navigate error: {nav}");
    session
}

const PAGE: &str = "<html><body><div id=\"test\">hello</div><span class=\"item\">1</span><span class=\"item\">2</span></body></html>";

/// The Document remote object must carry Chrome's `subtype: "node"`.
///
/// `Frame.#document()` / `evaluateHandle(() => document)` is the handle every
/// `document.$`/`$$`/`$eval`/`$$eval` call hangs off; without the subtype
/// Puppeteer builds a `CdpJSHandle` and the whole helper family is missing.
#[tokio::test]
async fn document_remote_object_reports_node_subtype() {
    let data_url = format!("data:text/html,{}", pct(PAGE));
    let (_port, ws_url) = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let session = attach_and_navigate(&mut ws, &data_url).await;

    let doc = eval_remote(&mut ws, &session, 6, "document").await;
    assert_eq!(doc["type"], serde_json::json!("object"), "document type: {doc}");
    assert_eq!(
        doc["subtype"],
        serde_json::json!("node"),
        "WKA86: `document` must report CDP subtype \"node\" (Chrome does) — \
         without it Puppeteer wraps the handle as a plain CdpJSHandle and \
         `document.$`/`$eval` throw 'is not a function': {doc}"
    );
    assert!(
        doc["objectId"].as_str().is_some_and(|s| !s.is_empty()),
        "the document handle must be callable by objectId: {doc}"
    );

    // Elements kept their subtype (the widening must not narrow anything).
    for (id, expr) in [
        (7i64, "document.body"),
        (8, "document.documentElement"),
        (9, "document.createElement('div')"),
        (10, "document.querySelector('#test')"),
    ] {
        let h = eval_remote(&mut ws, &session, id, expr).await;
        assert_eq!(h["subtype"], serde_json::json!("node"), "`{expr}` subtype: {h}");
    }

    // Non-nodes must stay non-nodes.
    let plain = eval_remote(&mut ws, &session, 11, "({a:1})").await;
    assert_eq!(plain["type"], serde_json::json!("object"), "plain object type: {plain}");
    assert!(
        plain.get("subtype").is_none() || plain["subtype"].is_null(),
        "a plain object must NOT get a subtype: {plain}"
    );
    let win = eval_remote(&mut ws, &session, 12, "window").await;
    assert!(
        win.get("subtype").is_none() || win["subtype"].is_null(),
        "window must NOT get a node subtype (nodeType is undefined there): {win}"
    );
}

/// `Runtime.callFunctionOn` with `this` = the document handle must hand back a
/// node-typed remote object too — Puppeteer's `$eval`/`$$eval` run the page
/// function through exactly this lane (`this.evaluate(pageFunction, element)`
/// on the adopted document handle).
#[tokio::test]
async fn call_function_on_document_this_reports_node_subtype() {
    let data_url = format!("data:text/html,{}", pct(PAGE));
    let (_port, ws_url) = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let session = attach_and_navigate(&mut ws, &data_url).await;

    let doc = eval_remote(&mut ws, &session, 6, "document").await;
    let object_id = doc["objectId"].as_str().expect("document objectId").to_string();

    let resp = call(
        &mut ws,
        7,
        "Runtime.callFunctionOn",
        serde_json::json!({
            "functionDeclaration": "function() { return this; }",
            "objectId": object_id,
            "returnByValue": false,
            "awaitPromise": true,
        }),
        Some(&session),
    )
    .await;
    assert!(resp.get("error").is_none(), "Runtime.callFunctionOn error: {resp}");
    assert!(
        resp["result"]["exceptionDetails"].is_null(),
        "`function(){ return this; }` threw on the document handle: {resp}"
    );
    let back = resp["result"]["result"].clone();
    assert_eq!(
        back["subtype"],
        serde_json::json!("node"),
        "WKA86: returning the document through callFunctionOn must keep the \
         node subtype (Puppeteer's $eval/$$eval lane): {back}"
    );
    assert!(
        back["objectId"].as_str().is_some_and(|s| !s.is_empty()),
        "round-tripped document handle needs a fresh objectId: {back}"
    );
}

/// The fix must stay **CDP-side**: the page sees an unmodified Document, and
/// no Puppeteer console helper leaks in as a page global.
#[tokio::test]
async fn node_subtype_widening_does_not_change_dom_semantics() {
    let data_url = format!("data:text/html,{}", pct(PAGE));
    let (_port, ws_url) = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let session = attach_and_navigate(&mut ws, &data_url).await;

    // nodeType is still the DOM truth — we widened the CDP *subtype*, not the
    // DOM: a document that reported nodeType 1 would break every
    // `Node.nodeType` consumer and WPT.
    assert_eq!(
        eval_value(&mut ws, &session, 6, "document.nodeType").await,
        serde_json::json!(9),
        "document.nodeType must remain 9"
    );
    assert_eq!(
        eval_value(&mut ws, &session, 7, "document.body.nodeType").await,
        serde_json::json!(1),
        "document.body.nodeType must remain 1"
    );
    assert_eq!(
        eval_value(&mut ws, &session, 8, "document instanceof Node").await,
        serde_json::json!(true),
        "document must still be an instance of the page's Node"
    );

    // Chrome parity: `document.$` / `window.$` are Puppeteer *Node-side*
    // helpers, never page globals. Injecting them would be both useless (the
    // failing `document.$` is a Node-side JSHandle method) and a fingerprint
    // leak, so they must stay absent.
    assert_eq!(
        eval_value(&mut ws, &session, 9, "typeof document.$").await,
        serde_json::json!("undefined"),
        "no page-side document.$ shim may be injected (Chrome has none)"
    );
    assert_eq!(
        eval_value(&mut ws, &session, 10, "typeof window.$ + ',' + typeof document.$eval + ',' + typeof window.$$")
            .await,
        serde_json::json!("undefined,undefined,undefined"),
        "no page-side $$/$eval shims may be injected (Chrome has none)"
    );
    assert_eq!(
        eval_value(&mut ws, &session, 11, "Object.keys(window).filter(function(k){return k.indexOf('__ky')===0;}).length")
            .await,
        serde_json::json!(0),
        "no __ky* globals may leak into the page realm"
    );
}
