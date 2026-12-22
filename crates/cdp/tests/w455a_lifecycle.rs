//! KYVELIX-W455A: per-navigation lifecycle isolation.
//!
//! The main realm reuses one global object across document loads, so page A's
//! window listeners/handlers, timers, observers, custom-element definitions
//! and pending callbacks must be torn down when page B commits. Same-document
//! (fragment) navigations must keep them; iframe navigation must isolate the
//! old frame realm.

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

fn data_url(html: &str) -> String {
    format!("data:text/html,{}", pct(html))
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

async fn attach<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>) -> String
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
    session
}

async fn navigate<S>(
    ws: &mut tokio_tungstenite::WebSocketStream<S>,
    session: &str,
    id: i64,
    url: &str,
) -> serde_json::Value
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let nav = call(ws, id, "Page.navigate", serde_json::json!({ "url": url }), Some(session)).await;
    assert!(nav.get("error").is_none(), "Page.navigate error: {nav}");
    nav
}

#[tokio::test]
async fn navigation_tears_down_previous_page_listeners_timers_observers() {
    let (_port, ws_url) = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let session = attach(&mut ws).await;

    let page_a = r#"<!doctype html><html><body><div id="a">A</div><script>
window.__aPing = 0; window.__aLoad = 0; window.__aOnload = 0; window.__aOnerror = 0;
window.__aTimer = 0; window.__aInterval = 0; window.__aMo = 0; window.__aPo = 0;
window.__aDoc = 0; window.__aEl = 0;
window.addEventListener('w455a-ping', function(){ window.__aPing++; });
window.addEventListener('load', function(){ window.__aLoad++; });
window.onload = function(){ window.__aOnload++; };
window.onerror = function(){ window.__aOnerror++; return true; };
document.addEventListener('w455a-doc', function(){ window.__aDoc++; });
document.body.addEventListener('w455a-el', function(){ window.__aEl++; });
setTimeout(function(){ window.__aTimer++; }, 80);
setInterval(function(){ window.__aInterval++; }, 80);
try { new MutationObserver(function(){ window.__aMo++; }).observe(document.body, { childList: true, subtree: true }); } catch (e) {}
try { new PerformanceObserver(function(){ window.__aPo++; }).observe({ type: 'mark' }); } catch (e) {}
try { customElements.define('x-w455a-a', class extends HTMLElement {}); } catch (e) {}
window.__aReady = true;
</script></body></html>"#;
    navigate(&mut ws, &session, 5, &data_url(page_a)).await;
    assert_eq!(
        eval_value(&mut ws, &session, 6, "window.__aReady === true").await,
        serde_json::json!(true),
        "page A script must run"
    );

    let page_b = r#"<!doctype html><html><body><div id="b">B</div><script>window.__bReady = true;</script></body></html>"#;
    navigate(&mut ws, &session, 7, &data_url(page_b)).await;
    assert_eq!(
        eval_value(&mut ws, &session, 8, "window.__bReady === true").await,
        serde_json::json!(true),
        "page B script must run"
    );

    // Trigger every event source on page B. Any surviving page-A callback
    // recreates its __a* global (the fresh-window reset deleted them).
    let trigger = r#"(function(){
        var out = {};
        out.onloadNull = (window.onload === null);
        out.onerrorNull = (window.onerror === null);
        out.ceGone = (customElements.get('x-w455a-a') === undefined);
        out.marks = performance.getEntriesByType('mark').length;
        try { window.dispatchEvent(new Event('w455a-ping')); } catch (e) {}
        try { document.dispatchEvent(new Event('w455a-doc')); } catch (e) {}
        try { document.body.dispatchEvent(new Event('w455a-el')); } catch (e) {}
        try { document.body.appendChild(document.createElement('span')); } catch (e) {}
        try { performance.mark('b'); } catch (e) {}
        try { setTimeout(function(){ throw new Error('w455a-boom'); }, 0); } catch (e) {}
        return JSON.stringify(out);
    })()"#;
    let v = eval_value(&mut ws, &session, 9, trigger).await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["onloadNull"], serde_json::json!(true), "window.onload must be cleared: {out}");
    assert_eq!(out["onerrorNull"], serde_json::json!(true), "window.onerror must be cleared: {out}");
    assert_eq!(out["ceGone"], serde_json::json!(true), "customElements registry must be fresh: {out}");
    assert_eq!(out["marks"], serde_json::json!(0), "performance marks must reset: {out}");

    // Let any surviving timers/intervals become due, then pump them.
    tokio::time::sleep(std::time::Duration::from_millis(160)).await;
    let check = r#"(function(){
        return JSON.stringify({
            ping: typeof window.__aPing,
            load: typeof window.__aLoad,
            onload: typeof window.__aOnload,
            onerror: typeof window.__aOnerror,
            timer: typeof window.__aTimer,
            interval: typeof window.__aInterval,
            mo: typeof window.__aMo,
            po: typeof window.__aPo,
            doc: typeof window.__aDoc,
            el: typeof window.__aEl
        });
    })()"#;
    let v = eval_value(&mut ws, &session, 10, check).await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    for k in ["ping", "load", "onload", "onerror", "timer", "interval", "mo", "po", "doc", "el"] {
        assert_eq!(
            out[k],
            serde_json::json!("undefined"),
            "page A callback `{k}` survived navigation: {out}"
        );
    }
}

#[tokio::test]
async fn same_document_hash_navigation_preserves_listeners() {
    let (_port, ws_url) = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let session = attach(&mut ws).await;

    let page = r#"<!doctype html><html><body><script>
window.__keep = 0;
window.addEventListener('w455a-keep', function(){ window.__keep++; });
</script></body></html>"#;
    let url = data_url(page);
    navigate(&mut ws, &session, 5, &url).await;

    // Same-document fragment navigation via location.hash.
    let _ = eval_value(&mut ws, &session, 6, "location.hash = '#frag'; 'ok'").await;
    let v = eval_value(
        &mut ws,
        &session,
        7,
        "window.dispatchEvent(new Event('w455a-keep')); JSON.stringify({keep: window.__keep, hash: location.hash})",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["keep"], serde_json::json!(1), "window listener must survive hash nav: {out}");
    assert_eq!(out["hash"], serde_json::json!("#frag"), "location.hash must update: {out}");

    // Same-document navigation through Page.navigate (fragment-only).
    let nav = navigate(&mut ws, &session, 8, &format!("{url}#frag2")).await;
    assert_eq!(nav["result"]["loaderId"], serde_json::json!(""), "fragment nav must be same-document: {nav}");
    let v = eval_value(
        &mut ws,
        &session,
        9,
        "window.dispatchEvent(new Event('w455a-keep')); JSON.stringify({keep: window.__keep})",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["keep"], serde_json::json!(2), "window listener must survive Page.navigate fragment nav: {out}");
}

#[tokio::test]
async fn iframe_navigation_isolates_old_frame_listeners() {
    let (_port, ws_url) = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let session = attach(&mut ws).await;

    let page = r#"<!doctype html><html><body>
<iframe id="f" srcdoc="<script>window.addEventListener('w455a-frame', function(){ parent.__frameFired = (parent.__frameFired||0)+1; });</script>"></iframe>
</body></html>"#;
    navigate(&mut ws, &session, 5, &data_url(page)).await;

    let v = eval_value(
        &mut ws,
        &session,
        6,
        r#"(function(){
            var f = document.getElementById('f');
            window.__oldFrameWin = f.contentWindow;
            f.srcdoc = '<script>window.__newFrame = true;<\/script>';
            return JSON.stringify({old: !!window.__oldFrameWin});
        })()"#,
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["old"], serde_json::json!(true), "old frame window must exist: {out}");

    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    let v = eval_value(
        &mut ws,
        &session,
        7,
        r#"(function(){
            var f = document.getElementById('f');
            var newWin = f.contentWindow;
            var out = { newFrame: !!(newWin && newWin.__newFrame), fired: typeof window.__frameFired };
            try { newWin.dispatchEvent(new Event('w455a-frame')); } catch (e) {}
            try { window.__oldFrameWin.dispatchEvent(new Event('w455a-frame')); } catch (e) {}
            out.firedAfter = typeof window.__frameFired;
            return JSON.stringify(out);
        })()"#,
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["newFrame"], serde_json::json!(true), "new frame document must load: {out}");
    assert_eq!(out["fired"], serde_json::json!("undefined"), "old frame listener must not fire: {out}");
    assert_eq!(out["firedAfter"], serde_json::json!("undefined"), "old frame listener must not fire after dispatch: {out}");
}
