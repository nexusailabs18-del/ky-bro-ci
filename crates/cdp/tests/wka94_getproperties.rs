//! KYVELIX-WKA94 — `Runtime.getProperties` objectId enumeration.
//!
//! Until this wave the arm was a stub: `{"result": []}` for **every**
//! objectId. Nothing in the CDP surface could enumerate a handle, and
//! Puppeteer's element collection (`page.$$` / `$$eval`) is built on exactly
//! that command:
//!
//! * `common/QueryHandler.queryAll` → `HandleIterator.transposeIterableHandle`
//! * → `fastTransposeIteratorHandle` → `array.getProperties()`
//! * → `cdp/JSHandle.getProperties` = `Runtime.getProperties {ownProperties:true}`
//!   keeping every entry with `enumerable: true` **and** a `value`
//! * → stops as soon as the returned map is empty.
//!
//! With the stub, the first batch was always empty, `$$` yielded `[]`, and
//! `page.$$eval('.item', els => els.length)` answered `0` — the single
//! remaining puppeteer failure on all three arms ("Expected 2 items, got 0",
//! WKA86 §3).
//!
//! These tests reproduce that conversation at the protocol level (no
//! Puppeteer) and pin the CDP shape Puppeteer needs: enumerable index
//! properties whose `value` is a **node** remote object with its own
//! `objectId`, `length` for array-likes, `get`/`set` for accessors, sane
//! `internalProperties`, and a handle argument that `Runtime.callFunctionOn`
//! can iterate.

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
    ws.send(tungstenite::Message::Text(msg.to_string()))
        .await
        .unwrap();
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
    assert!(
        resp.get("error").is_none(),
        "Runtime.evaluate error for `{expr}`: {resp}"
    );
    assert!(
        resp["result"]["exceptionDetails"].is_null(),
        "expression threw: `{expr}` => {resp}"
    );
    resp["result"]["result"].clone()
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
    assert!(
        resp.get("error").is_none(),
        "Runtime.evaluate error for `{expr}`: {resp}"
    );
    assert!(
        resp["result"]["exceptionDetails"].is_null(),
        "expression threw: `{expr}` => {resp}"
    );
    resp["result"]["result"]["value"].clone()
}

/// The exact request shape Puppeteer's `CdpJSHandle.getProperties` sends.
async fn get_props<S>(
    ws: &mut tokio_tungstenite::WebSocketStream<S>,
    session: &str,
    id: i64,
    object_id: &str,
) -> serde_json::Value
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let resp = call(
        ws,
        id,
        "Runtime.getProperties",
        serde_json::json!({
            "objectId": object_id,
            "ownProperties": true,
            "accessorPropertiesOnly": false,
            "generatePreview": true,
        }),
        Some(session),
    )
    .await;
    assert!(
        resp.get("error").is_none(),
        "Runtime.getProperties error: {resp}"
    );
    assert!(
        resp["result"]["exceptionDetails"].is_null(),
        "Runtime.getProperties threw: {resp}"
    );
    resp["result"].clone()
}

/// The properties Puppeteer keeps: `enumerable === true` with a `value`.
fn puppeteer_visible(props: &serde_json::Value) -> Vec<serde_json::Value> {
    props["result"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|p| {
            p["enumerable"].as_bool() == Some(true) && p.get("value").is_some_and(|v| !v.is_null())
        })
        .collect()
}

/// Boot a target, attach a flattened session, enable Runtime+Page, navigate.
async fn attach_and_navigate<S>(
    ws: &mut tokio_tungstenite::WebSocketStream<S>,
    data_url: &str,
) -> String
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let v = call(
        ws,
        1,
        "Target.createTarget",
        serde_json::json!({ "url": "about:blank" }),
        None,
    )
    .await;
    let target_id = v["result"]["targetId"]
        .as_str()
        .expect("targetId")
        .to_string();
    let v = call(
        ws,
        2,
        "Target.attachToTarget",
        serde_json::json!({ "targetId": target_id, "flatten": true }),
        None,
    )
    .await;
    let session = v["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();
    let _ = call(
        ws,
        3,
        "Runtime.enable",
        serde_json::json!({}),
        Some(&session),
    )
    .await;
    let _ = call(ws, 4, "Page.enable", serde_json::json!({}), Some(&session)).await;
    let nav = call(
        ws,
        5,
        "Page.navigate",
        serde_json::json!({ "url": data_url }),
        Some(&session),
    )
    .await;
    assert!(nav.get("error").is_none(), "Page.navigate error: {nav}");
    session
}

const PAGE: &str = "<html><body><div id=\"test\">hello</div><span class=\"item\">1</span><span class=\"item\">2</span></body></html>";

/// A plain object handle must enumerate its own properties — this is the
/// command that answered `{"result": []}` for every objectId before WKA94.
#[tokio::test]
async fn object_handle_enumerates_own_properties() {
    let data_url = format!("data:text/html,{}", pct(PAGE));
    let (_port, ws_url) = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let session = attach_and_navigate(&mut ws, &data_url).await;

    let obj = eval_remote(&mut ws, &session, 6, "({a:1,b:[1,2],c:document.body})").await;
    assert_eq!(
        obj["type"],
        serde_json::json!("object"),
        "the object literal type: {obj}"
    );
    assert!(
        obj["subtype"].is_null(),
        "a plain object must not carry a subtype: {obj}"
    );
    let oid = obj["objectId"]
        .as_str()
        .expect("object result needs an objectId")
        .to_string();

    let props = get_props(&mut ws, &session, 7, &oid).await;
    let list = props["result"].as_array().expect("result[]");
    assert_eq!(
        list.len(),
        3,
        "WKA94: getProperties must enumerate a, b and c (was 0 — the stub): {props}"
    );
    let by_name = |n: &str| {
        list.iter()
            .find(|p| p["name"] == serde_json::json!(n))
            .cloned()
    };

    let a = by_name("a").expect("property `a`");
    assert_eq!(a["enumerable"], serde_json::json!(true), "a: {a}");
    assert_eq!(a["configurable"], serde_json::json!(true), "a: {a}");
    assert_eq!(a["isOwn"], serde_json::json!(true), "a: {a}");
    assert_eq!(a["value"]["type"], serde_json::json!("number"), "a: {a}");
    assert_eq!(a["value"]["value"], serde_json::json!(1), "a: {a}");

    let b = by_name("b").expect("property `b`");
    assert_eq!(
        b["value"]["subtype"],
        serde_json::json!("array"),
        "an array property must be an array remote object: {b}"
    );
    assert!(
        b["value"]["objectId"].as_str().is_some(),
        "array property needs its own objectId: {b}"
    );

    let c = by_name("c").expect("property `c`");
    assert_eq!(
        c["value"]["subtype"],
        serde_json::json!("node"),
        "a DOM node property must report subtype \"node\": {c}"
    );
    assert!(
        c["value"]["objectId"].as_str().is_some(),
        "node property needs its own objectId: {c}"
    );

    // internalProperties keep the remote shape (DevTools/Playwright expand it).
    let internal = props["internalProperties"]
        .as_array()
        .expect("internalProperties[]");
    assert_eq!(
        internal[0]["name"],
        serde_json::json!("[[Prototype]]"),
        "internalProperties[0]: {internal:?}"
    );
    assert!(
        internal[0]["value"]["objectId"].as_str().is_some(),
        "[[Prototype]] must be a handle: {internal:?}"
    );
}

/// Arrays: `0..n-1` enumerable indices (what Puppeteer iterates) + `length`.
#[tokio::test]
async fn array_handle_exposes_indices_and_length() {
    let data_url = format!("data:text/html,{}", pct(PAGE));
    let (_port, ws_url) = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let session = attach_and_navigate(&mut ws, &data_url).await;

    let arr = eval_remote(&mut ws, &session, 6, "[1,2,3]").await;
    assert_eq!(
        arr["subtype"],
        serde_json::json!("array"),
        "array result: {arr}"
    );
    let oid = arr["objectId"]
        .as_str()
        .expect("array objectId")
        .to_string();

    let props = get_props(&mut ws, &session, 7, &oid).await;
    let list = props["result"].as_array().expect("result[]");
    for (i, want) in [(0, 1), (1, 2), (2, 3)] {
        let p = list
            .iter()
            .find(|p| p["name"] == serde_json::json!(i.to_string()))
            .unwrap_or_else(|| panic!("index {i} missing: {props}"));
        assert_eq!(p["enumerable"], serde_json::json!(true), "index {i}: {p}");
        assert_eq!(
            p["value"]["type"],
            serde_json::json!("number"),
            "index {i}: {p}"
        );
        assert_eq!(
            p["value"]["value"],
            serde_json::json!(want),
            "index {i}: {p}"
        );
    }
    let len = list
        .iter()
        .find(|p| p["name"] == serde_json::json!("length"))
        .expect("`length` must be reported");
    assert_eq!(len["value"]["value"], serde_json::json!(3), "length: {len}");
    // Non-enumerable, like Chrome's `length` (Puppeteer filters it out).
    assert_eq!(len["enumerable"], serde_json::json!(false), "length: {len}");
    // Puppeteer's own filter must see exactly the three indices.
    assert_eq!(
        puppeteer_visible(&props).len(),
        3,
        "Puppeteer keeps enumerable properties with a value only: {props}"
    );
}

/// NodeList/HTMLCollection (array-likes): the `$$` lane — every index must be
/// an enumerable **node** property carrying an objectId.
#[tokio::test]
async fn collection_handle_exposes_node_indices() {
    let data_url = format!("data:text/html,{}", pct(PAGE));
    let (_port, ws_url) = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let session = attach_and_navigate(&mut ws, &data_url).await;

    let nl = eval_remote(&mut ws, &session, 6, "document.querySelectorAll('.item')").await;
    let oid = nl["objectId"]
        .as_str()
        .expect("NodeList objectId")
        .to_string();
    let props = get_props(&mut ws, &session, 7, &oid).await;
    let visible = puppeteer_visible(&props);
    assert_eq!(
        visible.len(),
        2,
        "WKA94: a 2-element NodeList must hand Puppeteer 2 enumerable node \
         properties (this is what `page.$$` iterates): {props}"
    );
    for (i, p) in visible.iter().enumerate() {
        assert_eq!(
            p["name"],
            serde_json::json!(i.to_string()),
            "index name: {p}"
        );
        assert_eq!(
            p["value"]["subtype"],
            serde_json::json!("node"),
            "collection index {i} must be a node handle: {p}"
        );
        assert!(
            p["value"]["objectId"].as_str().is_some(),
            "collection index {i} needs an objectId: {p}"
        );
    }
    // `length` for the array-like (non-enumerable, so Puppeteer skips it).
    let len = props["result"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == serde_json::json!("length"))
        .cloned();
    if let Some(len) = len {
        assert_eq!(len["value"]["value"], serde_json::json!(2), "length: {len}");
    }

    // HTMLCollection (if the shim exposes one for this selector).
    let coll_len = eval_value(
        &mut ws,
        &session,
        8,
        "document.getElementsByClassName('item').length",
    )
    .await
    .as_i64()
    .unwrap_or(-1);
    if coll_len == 2 {
        let coll = eval_remote(
            &mut ws,
            &session,
            9,
            "document.getElementsByClassName('item')",
        )
        .await;
        let oid = coll["objectId"]
            .as_str()
            .expect("HTMLCollection objectId")
            .to_string();
        let props = get_props(&mut ws, &session, 10, &oid).await;
        assert_eq!(
            puppeteer_visible(&props).len(),
            2,
            "HTMLCollection must enumerate like the NodeList: {props}"
        );
    } else {
        eprintln!(
            "wka94: shim getElementsByClassName length={coll_len} — HTMLCollection arm skipped"
        );
    }
}

/// Promises / bound functions: enumeration must not throw, and
/// `internalProperties` must stay sane (Chrome's `[[Prototype]]`).
#[tokio::test]
async fn promise_and_bound_function_handles_are_sane() {
    let data_url = format!("data:text/html,{}", pct(PAGE));
    let (_port, ws_url) = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let session = attach_and_navigate(&mut ws, &data_url).await;

    let p = eval_remote(&mut ws, &session, 6, "Promise.resolve(42)").await;
    assert_eq!(p["subtype"], serde_json::json!("promise"), "promise: {p}");
    let oid = p["objectId"]
        .as_str()
        .expect("promise objectId")
        .to_string();
    let props = get_props(&mut ws, &session, 7, &oid).await;
    assert!(
        props["result"].is_array(),
        "promise getProperties must answer a list (not an error): {props}"
    );
    assert_eq!(
        props["internalProperties"][0]["name"],
        serde_json::json!("[[Prototype]]"),
        "promise internalProperties: {props}"
    );

    let bf = eval_remote(
        &mut ws,
        &session,
        8,
        "(function namedFn(a){return a+1;}).bind(null, 41)",
    )
    .await;
    assert_eq!(
        bf["type"],
        serde_json::json!("function"),
        "bound function: {bf}"
    );
    let oid = bf["objectId"]
        .as_str()
        .expect("bound function objectId")
        .to_string();
    let props = get_props(&mut ws, &session, 9, &oid).await;
    assert!(
        props["result"].is_array(),
        "bound-function getProperties must answer a list: {props}"
    );
}

/// The exact `$$eval` collection step, without Puppeteer: enumerate the array
/// handle, then hand the collected element handles back through
/// `Runtime.callFunctionOn` — that is how the page function receives them.
#[tokio::test]
async fn call_function_on_can_iterate_a_handle_from_get_properties() {
    let data_url = format!("data:text/html,{}", pct(PAGE));
    let (_port, ws_url) = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let session = attach_and_navigate(&mut ws, &data_url).await;

    // `Array.from(document.querySelectorAll('.item'))` — what Puppeteer's
    // transpose step produces page-side before `getProperties`.
    let arr = eval_remote(
        &mut ws,
        &session,
        6,
        "Array.from(document.querySelectorAll('.item'))",
    )
    .await;
    let oid = arr["objectId"]
        .as_str()
        .expect("array objectId")
        .to_string();
    let props = get_props(&mut ws, &session, 7, &oid).await;
    let visible = puppeteer_visible(&props);
    assert_eq!(visible.len(), 2, "two elements expected: {props}");
    let arg_ids: Vec<String> = visible
        .iter()
        .map(|p| {
            p["value"]["objectId"]
                .as_str()
                .expect("element objectId")
                .to_string()
        })
        .collect();

    // `$$eval(selector, els => els.length)` in its CDP terms.
    let resp = call(
        &mut ws,
        8,
        "Runtime.callFunctionOn",
        serde_json::json!({
            "functionDeclaration": "function(){ return this.length; }",
            "objectId": oid,
            "returnByValue": true,
            "awaitPromise": true,
        }),
        Some(&session),
    )
    .await;
    assert!(resp.get("error").is_none(), "callFunctionOn error: {resp}");
    assert!(
        resp["result"]["exceptionDetails"].is_null(),
        "iterating the array handle threw: {resp}"
    );
    assert_eq!(
        resp["result"]["result"]["value"],
        serde_json::json!(2),
        "this.length on the array handle: {resp}"
    );

    // Hand each element handle to the page function as an argument (Puppeteer
    // passes the collected handles in exactly this shape).
    let resp = call(
        &mut ws,
        9,
        "Runtime.callFunctionOn",
        serde_json::json!({
            "functionDeclaration": "function(el0, el1){ return el0.textContent + el1.textContent; }",
            "arguments": arg_ids.iter().map(|id| serde_json::json!({ "objectId": id })).collect::<Vec<_>>(),
            "returnByValue": true,
            "awaitPromise": true,
        }),
        Some(&session),
    )
    .await;
    assert!(resp.get("error").is_none(), "callFunctionOn error: {resp}");
    assert!(
        resp["result"]["exceptionDetails"].is_null(),
        "handle arguments from getProperties must resolve: {resp}"
    );
    assert_eq!(
        resp["result"]["result"]["value"],
        serde_json::json!("12"),
        "the collected element handles must be usable: {resp}"
    );
}

/// Unknown/released objectIds answer a VALID empty list (stub-OK spirit:
/// Puppeteer's `getProperties` does not catch protocol errors).
#[tokio::test]
async fn unknown_and_released_object_ids_answer_empty_list() {
    let data_url = format!("data:text/html,{}", pct(PAGE));
    let (_port, ws_url) = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let session = attach_and_navigate(&mut ws, &data_url).await;

    let bogus = call(
        &mut ws,
        6,
        "Runtime.getProperties",
        serde_json::json!({ "objectId": "not-an-object-id", "ownProperties": true }),
        Some(&session),
    )
    .await;
    assert!(
        bogus.get("error").is_none(),
        "unparseable objectId must not error: {bogus}"
    );
    assert_eq!(
        bogus["result"]["result"],
        serde_json::json!([]),
        "bogus: {bogus}"
    );

    let obj = eval_remote(&mut ws, &session, 7, "({x:1})").await;
    let oid = obj["objectId"].as_str().expect("objectId").to_string();
    assert_eq!(
        puppeteer_visible(&get_props(&mut ws, &session, 8, &oid).await).len(),
        1,
        "sanity: the handle is enumerable before release"
    );
    let _ = call(
        &mut ws,
        9,
        "Runtime.releaseObject",
        serde_json::json!({ "objectId": oid }),
        Some(&session),
    )
    .await;
    let after = get_props(&mut ws, &session, 10, &oid).await;
    assert!(
        after.get("error").is_none(),
        "released handle must not error: {after}"
    );
    assert_eq!(
        after["result"],
        serde_json::json!([]),
        "a released objectId enumerates to nothing: {after}"
    );
}

/// Enumeration must not disturb the page: no new globals, DOM untouched.
#[tokio::test]
async fn enumeration_leaves_the_page_untouched() {
    let data_url = format!("data:text/html,{}", pct(PAGE));
    let (_port, ws_url) = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let session = attach_and_navigate(&mut ws, &data_url).await;

    let before = eval_value(
        &mut ws,
        &session,
        6,
        "Object.keys(window).filter(function(k){return k.indexOf('__ky')===0;}).length + ':' + document.querySelectorAll('.item').length + ':' + document.body.children.length",
    )
    .await;
    let nl = eval_remote(&mut ws, &session, 7, "document.querySelectorAll('.item')").await;
    let oid = nl["objectId"].as_str().expect("objectId").to_string();
    let _ = get_props(&mut ws, &session, 8, &oid).await;
    let after = eval_value(
        &mut ws,
        &session,
        9,
        "Object.keys(window).filter(function(k){return k.indexOf('__ky')===0;}).length + ':' + document.querySelectorAll('.item').length + ':' + document.body.children.length",
    )
    .await;
    assert_eq!(before, after, "getProperties must not change the page");
}
