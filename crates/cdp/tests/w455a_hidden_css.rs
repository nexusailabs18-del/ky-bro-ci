//! KYVELIX-W455A: hidden CSS content must not leak into extraction.
//!
//! Extraction mode defers stylesheets (W411A/W416A) and answers innerText /
//! stub geometry from the visibility-only index (W423A). A lazy external
//! `<link rel=stylesheet>` with a `data:` URL was skipped by the prelude's
//! sheet-text collector, so class-hidden content leaked into innerText and
//! stub geometry. This test covers inline `<style>`, ancestor-hidden and a
//! lazy `data:` stylesheet before and after getComputedStyle escalation.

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

#[tokio::test]
async fn extraction_excludes_class_and_ancestor_hidden_content() {
    // Extraction mode: stub geometry + lazy CSS + inline visibility.
    let saved: Vec<(String, Option<String>)> = [
        "KYVELIX_EXTRACTION_MODE",
        "KYVELIX_SCRAPE_STUB_GEOMETRY",
        "KYVELIX_SCRAPE_LAZY_CSS",
        "KYVELIX_SCRAPE_INLINE_VIS",
        "KYVELIX_SCRAPE_PERSONA_VIEWPORT",
        "KYVELIX_SCRAPE_VIEWPORT_WIDTH",
        "KYVELIX_SCRAPE_VIEWPORT_HEIGHT",
        "KYVELIX_SCRAPE_PERSONA_SEED",
    ]
    .iter()
    .map(|k| (k.to_string(), std::env::var(k).ok()))
    .collect();
    for k in [
        "KYVELIX_SCRAPE_STUB_GEOMETRY",
        "KYVELIX_SCRAPE_LAZY_CSS",
        "KYVELIX_SCRAPE_INLINE_VIS",
        "KYVELIX_SCRAPE_PERSONA_VIEWPORT",
        "KYVELIX_SCRAPE_VIEWPORT_WIDTH",
        "KYVELIX_SCRAPE_VIEWPORT_HEIGHT",
        "KYVELIX_SCRAPE_PERSONA_SEED",
    ] {
        std::env::remove_var(k);
    }
    std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");

    let (_port, ws_url) = start_server().await;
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

    let page = r#"<!doctype html><html><head>
<style>.cls-hidden{display:none} .anc-hidden{display:none}</style>
<link rel="stylesheet" href="data:text/css,.lazy-hidden%7Bdisplay%3Anone%7D">
</head><body>
<div id="visible">VISIBLE_TOKEN</div>
<div id="class-hidden" class="cls-hidden">CLASS_TOKEN</div>
<div id="ancestor-hidden" class="anc-hidden"><span id="ancestor-child">ANCESTOR_TOKEN</span></div>
<div id="lazy-hidden" class="lazy-hidden">LAZY_TOKEN</div>
<div id="inline-hidden" style="display:none">INLINE_TOKEN</div>
</body></html>"#;
    let url = format!("data:text/html,{}", pct(page));
    let nav = call(&mut ws, 5, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "Page.navigate error: {nav}");

    // Before any getComputedStyle: innerText + stub geometry must already
    // exclude class/ancestor/lazy/inline hidden content.
    let before = r#"(function(){
        var it = document.body.innerText;
        return JSON.stringify({
            hasVisible: it.indexOf('VISIBLE_TOKEN') >= 0,
            hasClass: it.indexOf('CLASS_TOKEN') >= 0,
            hasAncestor: it.indexOf('ANCESTOR_TOKEN') >= 0,
            hasLazy: it.indexOf('LAZY_TOKEN') >= 0,
            hasInline: it.indexOf('INLINE_TOKEN') >= 0,
            classOW: document.getElementById('class-hidden').offsetWidth,
            ancestorOW: document.getElementById('ancestor-child').offsetWidth,
            lazyOW: document.getElementById('lazy-hidden').offsetWidth,
            lazyOH: document.getElementById('lazy-hidden').offsetHeight,
            inlineOW: document.getElementById('inline-hidden').offsetWidth
        });
    })()"#;
    let v = eval_value(&mut ws, &session, 6, before).await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["hasVisible"], serde_json::json!(true), "visible token missing: {out}");
    assert_eq!(out["hasClass"], serde_json::json!(false), "class-hidden token leaked: {out}");
    assert_eq!(out["hasAncestor"], serde_json::json!(false), "ancestor-hidden token leaked: {out}");
    assert_eq!(out["hasLazy"], serde_json::json!(false), "lazy data: CSS token leaked: {out}");
    assert_eq!(out["hasInline"], serde_json::json!(false), "inline-hidden token leaked: {out}");
    assert_eq!(out["classOW"], serde_json::json!(0), "class-hidden box must be 0: {out}");
    assert_eq!(out["ancestorOW"], serde_json::json!(0), "ancestor-hidden box must be 0: {out}");
    assert_eq!(out["lazyOW"], serde_json::json!(0), "lazy-hidden box must be 0: {out}");
    assert_eq!(out["lazyOH"], serde_json::json!(0), "lazy-hidden height must be 0: {out}");
    assert_eq!(out["inlineOW"], serde_json::json!(0), "inline-hidden box must be 0: {out}");

    // After getComputedStyle escalation: computed display:none and the same
    // extraction exclusions must hold.
    let after = r#"(function(){
        var ids = ['class-hidden','lazy-hidden','inline-hidden'];
        var cs = {};
        for (var i = 0; i < ids.length; i++) {
            var e = document.getElementById(ids[i]);
            var c = getComputedStyle(e);
            cs[ids[i]] = [c.display, c.visibility];
        }
        var it = document.body.innerText;
        return JSON.stringify({
            cs: cs,
            hasClass: it.indexOf('CLASS_TOKEN') >= 0,
            hasAncestor: it.indexOf('ANCESTOR_TOKEN') >= 0,
            hasLazy: it.indexOf('LAZY_TOKEN') >= 0,
            hasInline: it.indexOf('INLINE_TOKEN') >= 0,
            lazyOW: document.getElementById('lazy-hidden').offsetWidth,
            lazyOH: document.getElementById('lazy-hidden').offsetHeight,
            classOW: document.getElementById('class-hidden').offsetWidth,
            ancestorOW: document.getElementById('ancestor-child').offsetWidth
        });
    })()"#;
    let v = eval_value(&mut ws, &session, 7, after).await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["cs"]["class-hidden"][0], serde_json::json!("none"), "class computed display: {out}");
    assert_eq!(out["cs"]["lazy-hidden"][0], serde_json::json!("none"), "lazy computed display: {out}");
    assert_eq!(out["cs"]["inline-hidden"][0], serde_json::json!("none"), "inline computed display: {out}");
    assert_eq!(out["hasClass"], serde_json::json!(false), "class token leaked after escalation: {out}");
    assert_eq!(out["hasAncestor"], serde_json::json!(false), "ancestor token leaked after escalation: {out}");
    assert_eq!(out["hasLazy"], serde_json::json!(false), "lazy token leaked after escalation: {out}");
    assert_eq!(out["hasInline"], serde_json::json!(false), "inline token leaked after escalation: {out}");
    assert_eq!(out["lazyOW"], serde_json::json!(0), "lazy box after escalation: {out}");
    assert_eq!(out["lazyOH"], serde_json::json!(0), "lazy height after escalation: {out}");
    assert_eq!(out["classOW"], serde_json::json!(0), "class box after escalation: {out}");
    assert_eq!(out["ancestorOW"], serde_json::json!(0), "ancestor box after escalation: {out}");

    for (k, val) in saved {
        match val {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
}
