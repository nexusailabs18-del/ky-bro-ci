//! KYVELIX-WKA4: model-aware degradation of the native DOM surface.
//!
//! The W512A contract is fail-closed: an unserved DOM name throws and cdp
//! retires the realm and re-runs the page in the legacy JS shim. That is the
//! right answer when the shim has a real implementation to offer — and pure
//! waste when it does not, because the fallback then re-tokenises the whole
//! document (vercel 622 KB -> 431 ms; aliexpress 5.8 s) to reach the same
//! `undefined`.
//!
//! WKA4 therefore degrades names Chrome 131 does not have either
//! (`createEventObject`, `doScroll`, `prerendering`, expandos) and keeps
//! failing closed for names the prelude's own JS DOM models (`cloneNode`).
//! These tests pin both halves of that boundary.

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

async fn open_page(
    ws_url: &str,
) -> (
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    String,
) {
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

async fn nav_data(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    session: &str,
    id: i64,
    html: &str,
) {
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

// Both tests mutate process env; serialize them even if the suite is ever run
// without --test-threads=1.
static ENV_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The three real-world fallback triggers measured in WKA1 (react.dev,
/// usa.gov, aliexpress) plus an element expando: all four must now keep the
/// native realm alive and answer like Chrome. Document-level *unknown* names
/// stay fail-closed on purpose (the shim's document is a plain object literal,
/// so its surface cannot be probed the way the element class hierarchy can).
#[tokio::test]
async fn wka4_absent_in_chrome_names_keep_native_alive() {
    let _serial = ENV_SERIAL.lock().await;
    let saved = enable_native();
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;

    let page = r#"<!doctype html><html><body><div id="root"></div>
<script>
window.__runs = (window.__runs || 0) + 1;
window.__a = (document.createEventObject === undefined);
window.__b = (document.documentElement.doScroll === undefined);
window.__c = (document.prerendering === false);
var el = document.getElementById('root');
el.kyCustom = 'x';
window.__e = (el.kyCustom === 'x');
// ordinary DOM work must still be served from the arena
var d = document.createElement('span');
d.id = 'made';
d.textContent = 'hello';
el.appendChild(d);
window.__f = document.querySelectorAll('#made').length;
</script></body></html>"#;
    nav_data(&mut ws, &session, 5, page).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    let v = eval_value(
        &mut ws,
        &session,
        6,
        "(function(){var I=globalThis[Symbol.for('kyvelix.internal')]||{};return JSON.stringify({runs:window.__runs,a:window.__a,b:window.__b,c:window.__c,e:window.__e,f:window.__f,native:!!I.__kyNativeDomActive,degraded:(I.__kyNativeDomDegraded||[]).length});})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["runs"], serde_json::json!(1), "script ran once (no replay): {out}");
    assert_eq!(out["native"], serde_json::json!(true), "native realm survived: {out}");
    assert_eq!(out["a"], serde_json::json!(true), "document.createEventObject absent: {out}");
    assert_eq!(out["b"], serde_json::json!(true), "element.doScroll absent: {out}");
    assert_eq!(out["c"], serde_json::json!(true), "document.prerendering === false: {out}");
    assert_eq!(out["e"], serde_json::json!(true), "element expando kept: {out}");
    assert_eq!(out["f"], serde_json::json!(1), "arena DOM ops still served: {out}");
    assert!(
        out["degraded"].as_u64().unwrap_or(0) >= 3,
        "degrade record populated for diagnostics: {out}"
    );
    restore_env(saved);
}

/// The fail-closed half is unchanged: a name the prelude's JS DOM models but
/// the native surface cannot serve (`cloneNode`) still falls back — and the
/// page still runs exactly once (W512A fresh-realm contract).
#[tokio::test]
async fn wka4_modelled_name_still_fails_closed() {
    let _serial = ENV_SERIAL.lock().await;
    let saved = enable_native();
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;

    let page = r#"<!doctype html><html><body><div id="root"></div>
<script>
window.__runs = (window.__runs || 0) + 1;
var d = document.createElement('div');
d.id = 'added';
document.getElementById('root').appendChild(d);
var c = d.cloneNode(true);
window.__clone = !!c;
</script></body></html>"#;
    nav_data(&mut ws, &session, 7, page).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    let v = eval_value(
        &mut ws,
        &session,
        8,
        "(function(){var I=globalThis[Symbol.for('kyvelix.internal')]||{};return JSON.stringify({runs:window.__runs,clone:window.__clone,native:!!I.__kyNativeDomActive,added:document.querySelectorAll('#added').length});})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["runs"], serde_json::json!(1), "script ran once: {out}");
    assert_eq!(out["native"], serde_json::json!(false), "modelled gap still falls back: {out}");
    assert_eq!(out["clone"], serde_json::json!(true), "shim cloneNode ran: {out}");
    assert_eq!(out["added"], serde_json::json!(1), "no duplicated appendChild: {out}");
    restore_env(saved);
}

/// A client-rendered page wipes its server-rendered content and rebuilds it
/// from JS. If the native attempt destroys most of the inline-visible text the
/// page would silently end up EMPTY (react.dev: 8,383 -> 0 chars, 99 elements,
/// no exception), so the wipe must route into the same single fresh-realm
/// fallback as an unsupported API.
#[tokio::test]
async fn wka4_content_wipe_falls_back() {
    let _serial = ENV_SERIAL.lock().await;
    let saved = enable_native();
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;

    let filler = "server rendered text ".repeat(20); // > 200 inline chars
    let page = format!(
        r#"<!doctype html><html><body><div id="root">{filler}</div>
<script>
var r = document.getElementById('root');
r.textContent = '';
r.textContent = 'rebuilt';
window.__runs = (window.__runs || 0) + 1;
</script></body></html>"#
    );
    nav_data(&mut ws, &session, 9, &page).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let v = eval_value(
        &mut ws,
        &session,
        10,
        "(function(){var I=globalThis[Symbol.for('kyvelix.internal')]||{};var r=document.getElementById('root');return JSON.stringify({runs:window.__runs,native:!!I.__kyNativeDomActive,text:r?r.textContent:null});})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["runs"], serde_json::json!(1), "script ran once in the fresh realm: {out}");
    assert_eq!(out["native"], serde_json::json!(false), "wipe falls back to the shim: {out}");
    assert_eq!(out["text"], serde_json::json!("rebuilt"), "rebuilt content present: {out}");
    restore_env(saved);
}

/// KYVELIX-WKA4/WKA8: the ChildNode mixin (`after`/`before`/`replaceWith`)
/// must be served natively AND allowed through the Proxy. WKA8 pinned
/// nextjs.org's `<html id="__next_error__">` (70 chars) to
/// `TypeError: c.after is not a function` inside React 19's hydration commit;
/// post-load the Proxy answers `undefined` for unlisted names, so the page's
/// own error boundary replaced the document.
#[tokio::test]
async fn wka4_childnode_mixin_served() {
    let _serial = ENV_SERIAL.lock().await;
    let saved = enable_native();
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;

    let page = r#"<!doctype html><html><body><div id="root"><b id="anchor">A</b></div>
<script>
var root = document.getElementById('root');
var anchor = document.getElementById('anchor');
window.__t = [];
window.__t.push(typeof anchor.after, typeof anchor.before, typeof anchor.replaceWith);
var tail = document.createElement('i'); tail.id = 'tail'; tail.textContent = 'T';
anchor.after(tail, 'plain');
var head = document.createElement('u'); head.id = 'head'; head.textContent = 'H';
anchor.before(head);
var rep = document.createElement('em'); rep.id = 'rep'; rep.textContent = 'R';
anchor.replaceWith(rep);
window.__html = root.innerHTML;
</script></body></html>"#;
    nav_data(&mut ws, &session, 11, page).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let v = eval_value(
        &mut ws,
        &session,
        12,
        "(function(){var I=globalThis[Symbol.for('kyvelix.internal')]||{};return JSON.stringify({t:window.__t,html:window.__html,native:!!I.__kyNativeDomActive});})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["native"], serde_json::json!(true), "native stayed on: {out}");
    assert_eq!(
        out["t"],
        serde_json::json!(["function", "function", "function"]),
        "ChildNode methods are functions: {out}"
    );
    let html = out["html"].as_str().unwrap_or("");
    assert!(html.contains("id=\"head\""), "before() inserted: {out}");
    assert!(html.contains("id=\"rep\""), "replaceWith() inserted: {out}");
    assert!(html.contains("id=\"tail\""), "after() inserted: {out}");
    assert!(!html.contains("id=\"anchor\""), "replaceWith() removed the target: {out}");
    restore_env(saved);
}

/// KYVELIX-WKA14/WKA24: a DEFERRED wipe — a client-rendered app that replaces
/// the server-rendered DOM from a timer rather than synchronously.
///
/// WKA24 changed the DEFAULT: the probe no longer pumps page timers before
/// `DOMContentLoaded` (that pump was measured to break hydrated frameworks —
/// vercel.com 2,771 ms/3,706 chars at 0 ms vs 68 s timeout at 1,200 ms;
/// nextjs.org 1,768 ms at 0 ms vs 61 s timeout at 400 ms), so a deferred wipe
/// is no longer observed by pumping. The pump remains available as an explicit
/// measurement mode (`KYVELIX_NATIVE_DOM_WIPE_MS`), and this test pins THAT
/// mode: with a 400 ms pump the 160 ms deferred wipe is seen and the page falls
/// back to the shim exactly once.
#[tokio::test]
async fn wka14_deferred_wipe_falls_back() {
    let _serial = ENV_SERIAL.lock().await;
    let mut saved = enable_native();
    saved.extend(save_env(&["KYVELIX_NATIVE_DOM_WIPE_MS"]));
    std::env::set_var("KYVELIX_NATIVE_DOM_WIPE_MS", "400");
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;

    let filler = "server rendered text ".repeat(20); // > 200 inline chars
    // `>= 8` scripts is the WKA4 "heavy-JS" shape that armed the pump.
    let page = format!(
        r#"<!doctype html><html><body><div id="root">{filler}</div>
<script></script><script></script><script></script><script></script>
<script></script><script></script><script></script>
<script>
var r = document.getElementById('root');
setTimeout(function () {{
  r.textContent = '';
  r.textContent = 'rebuilt';
  window.__runs = (window.__runs || 0) + 1;
}}, 160);
</script></body></html>"#
    );
    nav_data(&mut ws, &session, 13, &page).await;
    // The shim re-run in the fresh realm schedules the same 160 ms timer.
    tokio::time::sleep(Duration::from_millis(700)).await;

    let v = eval_value(
        &mut ws,
        &session,
        14,
        "(function(){var I=globalThis[Symbol.for('kyvelix.internal')]||{};var r=document.getElementById('root');return JSON.stringify({runs:window.__runs,native:!!I.__kyNativeDomActive,text:r?r.textContent:null});})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(
        out["native"],
        serde_json::json!(false),
        "an explicit pump still detects the deferred wipe and falls back: {out}"
    );
    assert_eq!(out["text"], serde_json::json!("rebuilt"), "rebuilt content present: {out}");
    assert_eq!(out["runs"], serde_json::json!(1), "the page ran once (fresh realm): {out}");
    restore_env(saved);
}

/// KYVELIX-WKA24: the DEFAULT probe must not pump page timers. The measured
/// failure mode was a *pre-DCL* pump running a hydrated framework's timer, which
/// wiped the SSR tree and ballooned DCL (vercel.com: 2.4 s → 8.3 s, text
/// 3,706 → 20). The probe step snippet counts its own pump rounds in
/// `I.__kyWka24Rounds`; with the default (no pump) that counter must stay
/// absent, the native realm must stay active and the SSR text must survive.
#[tokio::test]
async fn wka24_no_page_timer_runs_before_dcl() {
    let _serial = ENV_SERIAL.lock().await;
    let mut saved = enable_native();
    saved.extend(save_env(&["KYVELIX_NATIVE_DOM_WIPE_MS"]));
    std::env::remove_var("KYVELIX_NATIVE_DOM_WIPE_MS");
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;

    let filler = "server rendered text ".repeat(20); // > 200 inline chars
    let page = format!(
        r#"<!doctype html><html><body><div id="root">{filler}</div>
<script></script><script></script><script></script><script></script>
<script></script><script></script><script></script>
<script>
window.__dclFired = 0;
document.addEventListener('DOMContentLoaded', function () {{ window.__dclFired = 1; }});
setTimeout(function () {{ window.__timerRan = (window.__timerRan|0) + 1; }}, 0);
</script></body></html>"#
    );
    nav_data(&mut ws, &session, 21, &page).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let v = eval_value(
        &mut ws,
        &session,
        22,
        "(function(){var I=globalThis[Symbol.for('kyvelix.internal')]||{};var r=document.getElementById('root');return JSON.stringify({probeRounds:I.__kyWka24Rounds|0,native:!!I.__kyNativeDomActive,text:r?r.textContent.length:null});})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(
        out["native"],
        serde_json::json!(true),
        "a healthy SSR-shaped page keeps the native realm: {out}"
    );
    assert_eq!(
        out["probeRounds"],
        serde_json::json!(0),
        "the default probe must not pump page timers: {out}"
    );
    assert!(
        out["text"].as_u64().unwrap_or(0) >= 200,
        "the server-rendered text survives the probe: {out}"
    );
    restore_env(saved);
}

/// KYVELIX-WKA24: the opt-in measurement pump is still wired — with
/// `KYVELIX_NATIVE_DOM_WIPE_MS` set the step snippet runs and counts rounds.
#[tokio::test]
async fn wka24_optin_pump_counts_rounds() {
    let _serial = ENV_SERIAL.lock().await;
    let mut saved = enable_native();
    saved.extend(save_env(&["KYVELIX_NATIVE_DOM_WIPE_MS"]));
    std::env::set_var("KYVELIX_NATIVE_DOM_WIPE_MS", "200");
    let (_port, ws_url) = start_server().await;
    let (mut ws, session) = open_page(&ws_url).await;

    let filler = "server rendered text ".repeat(20);
    let page = format!(
        r#"<!doctype html><html><body><div id="root">{filler}</div>
<script></script><script></script><script></script><script></script>
<script></script><script></script><script></script>
<script>window.__keep = 1;</script></body></html>"#
    );
    nav_data(&mut ws, &session, 31, &page).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let v = eval_value(
        &mut ws,
        &session,
        32,
        "(function(){var I=globalThis[Symbol.for('kyvelix.internal')]||{};return JSON.stringify({probeRounds:I.__kyWka24Rounds|0,native:!!I.__kyNativeDomActive});})()",
    )
    .await;
    let out: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(out["native"], serde_json::json!(true), "no wipe → native stays: {out}");
    assert!(
        out["probeRounds"].as_u64().unwrap_or(0) > 0,
        "the opt-in pump must run and count rounds: {out}"
    );
    restore_env(saved);
}

/// KYVELIX-WKA24: the pre-load wipe predictor. The measured wipe class is the
/// classic Pages-Router bootstrap payload (`__NEXT_DATA__`); App-Router
/// streaming pages (`__next_f`) are measured correct under native and must NOT
/// be predicted. Pure function, no engine needed.
#[tokio::test]
async fn wka24_predicts_pages_router_wipe_only() {
    let _serial = ENV_SERIAL.lock().await;
    let saved = save_env(&["KYVELIX_NATIVE_DOM_PREDICT"]);
    std::env::remove_var("KYVELIX_NATIVE_DOM_PREDICT");
    // Pages Router (react.dev) — predicted.
    assert!(cdp::dispatch::wka24_predicted_wipe_for_test(
        r#"<script id="__NEXT_DATA__" type="application/json">{"props":{}}</script>"#
    ));
    // App Router streaming (nextjs.org / vercel.com) — not predicted.
    assert!(!cdp::dispatch::wka24_predicted_wipe_for_test(
        r#"<script>self.__next_f.push([1,"..."])</script>"#
    ));
    // `=all` restores the broad WKA21 Next.js rejection.
    std::env::set_var("KYVELIX_NATIVE_DOM_PREDICT", "all");
    assert!(cdp::dispatch::wka24_predicted_wipe_for_test(
        r#"<script>self.__next_f.push([1,"..."])</script>"#
    ));
    // `=off` disables prediction entirely.
    std::env::set_var("KYVELIX_NATIVE_DOM_PREDICT", "off");
    assert!(!cdp::dispatch::wka24_predicted_wipe_for_test(
        r#"<script id="__NEXT_DATA__" type="application/json">{}</script>"#
    ));
    restore_env(saved);
}
