//! KYVELIX-W691A — stub-geometry memo freshness (crates/cdp only, no prelude
//! behaviour change outside the W668A fast path).
//!
//! Two stale-memo holes found by the W689A audit of W668A:
//!
//! 1. `__kyW668StubGeom`'s per-element memo key carried the viewport WIDTH but
//!    not the HEIGHT, while the `html`/`body` boxes are `vh`-dependent — so an
//!    `Emulation.setDeviceMetricsOverride` that changed only the height left a
//!    stale `getBoundingClientRect().height` for every cached element.
//! 2. `__kyW668OwnVis`'s memo signature was class/id/inline-style/hidden +
//!    sheet COUNT only, so a cascade-dependent answer carried no ANCESTOR state:
//!    the per-element record stayed valid while an ancestor changed. (Today the
//!    stub's cheap cascade models single-compound selectors only, so the
//!    reachable ancestor input is the ancestor walk's own per-element answer;
//!    the W691A ancestor-chain key closes the hole for the combinator case too
//!    and keeps the record honest either way — see the scope note on the
//!    second test.)
//!
//! Both are asserted through the real CDP surface (`Emulation.*` + geometry
//! reads), on the LEGACY shim path (native DOM forced off) where the W668A
//! stub answers geometry.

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
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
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
    // Bounded: a hung command must FAIL the test, not stall the whole cdp
    // suite (which runs with --test-threads=1).
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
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

/// Boot an extraction-mode server on the LEGACY shim path, load `html` and
/// hand back the live (ws, session) pair.
async fn boot_extraction(html: &str) -> (tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>, String) {
    std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");
    std::env::remove_var("KYVELIX_SCRAPE_STUB_GEOMETRY");
    std::env::remove_var("KYVELIX_SCRAPE_STUB_FAST");
    std::env::set_var("KYVELIX_NATIVE_DOM", "0");
    std::env::remove_var("KYVELIX_VIRTUAL_VIEWPORT");
    let ws_url = start_server().await;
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
    let data_url = format!("data:text/html,{}", pct(html));
    let nav = call(&mut ws, 5, "Page.navigate", serde_json::json!({ "url": data_url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "Page.navigate error: {nav}");
    (ws, session)
}

/// W691A (1): the stub memo must be keyed on the viewport HEIGHT too.
///
/// `html`/`body` box heights are derived from `vh`, so a height-only
/// `Emulation.setDeviceMetricsOverride` must be visible on the very next
/// `getBoundingClientRect()` — with the W668A key (`vw` only) the cached
/// 768-derived height survived the override.
#[tokio::test]
async fn w691a_stub_geom_memo_tracks_viewport_height() {
    let (mut ws, session) = boot_extraction("<html><body><div id=\"x\">x</div></body></html>").await;
    // NOTE: `void window.innerHeight` comes FIRST on purpose — reading a window
    // geometry property is what runs the (lazily installed) fp geometry stage
    // that applies a device-metrics override into the dom viewport constants,
    // so this mirrors what a real page's first geometry probe does.
    let read = r#"(() => {
        const I = globalThis[Symbol.for('kyvelix.internal')] || {};
        void window.innerHeight;
        const r = document.body.getBoundingClientRect();
        return JSON.stringify({
          extract: I.__kyExtractMode === true,
          stubFast: I.__kyScrapeStubFast !== false,
          h: Math.round(r.height),
          vh: (typeof window.innerHeight === 'number') ? Math.round(window.innerHeight) : null,
        });
    })()"#;
    let before = eval_value(&mut ws, &session, 7, read).await;
    let before: serde_json::Value = serde_json::from_str(before.as_str().unwrap()).unwrap();
    assert_eq!(before["extract"], serde_json::json!(true), "extraction mode must be on: {before}");
    assert_eq!(before["stubFast"], serde_json::json!(true), "the O(1) stub must be on: {before}");
    let h0 = before["h"].as_f64().expect("body height before");

    // Height-only override (the exact case the audit named).
    let ov = call(
        &mut ws,
        8,
        "Emulation.setDeviceMetricsOverride",
        serde_json::json!({ "width": 1024, "height": 400, "deviceScaleFactor": 1, "mobile": false }),
        Some(&session),
    )
    .await;
    assert!(ov.get("error").is_none(), "setDeviceMetricsOverride error: {ov}");

    // Touch a window geometry property so the (lazily installed) fp geometry
    // stage re-applies the override into the dom viewport constants, then read
    // the SAME element's box again — the memo must have been invalidated.
    let after = eval_value(&mut ws, &session, 9, read).await;
    let after: serde_json::Value = serde_json::from_str(after.as_str().unwrap()).unwrap();
    let h1 = after["h"].as_f64().expect("body height after");
    assert_eq!(
        h1,
        384.0,
        "W691A: body gBCR height must follow a HEIGHT-only metrics override \
         (400 - 16 = 384); a stale {h0} means the memo key ignores `vh` — {after}"
    );
    assert_ne!(h0, h1, "W691A: the cached box must not survive the override — {before} / {after}");

    // A repeat read must be a memo HIT (stable, no flap) at the new height.
    let again = eval_value(&mut ws, &session, 10, read).await;
    let again: serde_json::Value = serde_json::from_str(again.as_str().unwrap()).unwrap();
    assert_eq!(
        again["h"].as_f64(),
        Some(384.0),
        "W691A: the memoized box must stay stable at the overridden height — {again}"
    );
}

/// W691A (2): an ancestor class change AFTER a lazy-CSS escalation must not
/// leave a stale DESCENDANT box.
///
/// The child's box is answered by walking the ancestors, so the parent's own
/// cascade answer must be re-derived when its class flips — and the child must
/// not be poisoned by a cached "visible" answer.
///
/// SCOPE NOTE (honest): the stub's cheap cascade (`__kySheetRules`) models
/// single-compound selectors only — a descendant rule like
/// `.hid .kid{display:none}` is dropped there on purpose, so the stub box for
/// such an element stays approximate (the extraction TEXT and
/// `getComputedStyle` still see it, via the real cascade). What is reachable in
/// this path is the ANCESTOR WALK, which is what this test pins; the W691A
/// ancestor-chain memo key keeps the per-element answer honest for both.
#[tokio::test]
async fn w691a_ancestor_visibility_memo_is_not_stale() {
    let html = "<html><head><style>.selfhid{display:none}</style></head>\
                <body><div id=\"p\"><span id=\"k\">K</span></div></body></html>";
    let (mut ws, session) = boot_extraction(html).await;

    // Escalate: the first getComputedStyle sets __kyCssLazyDone, which turns
    // the per-element cascade ON for the stub (`__kyW668UseCascade`).
    let escalate = r#"(() => {
        const k = document.getElementById('k');
        void getComputedStyle(k).display;
        // Warm the memo with a VISIBLE answer (the stale-memo setup).
        const w = k.offsetWidth;
        return JSON.stringify({ w: w });
    })()"#;
    let v = eval_value(&mut ws, &session, 7, escalate).await;
    let v: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert!(
        v["w"].as_f64().unwrap_or(0.0) > 0.0,
        "the child must start visible (the parent has no .selfhid): {v}"
    );

    // Class the PARENT: the child's own class/id/inline style and the sheet
    // count are unchanged, so only an ancestor-aware answer notices.
    let hide = r#"(() => {
        const p = document.getElementById('p');
        const k = document.getElementById('k');
        p.className = 'selfhid';
        const w = k.offsetWidth, h = k.offsetHeight;
        const disp = getComputedStyle(p).display;
        return JSON.stringify({ w: w, h: h, display: disp });
    })()"#;
    let v = eval_value(&mut ws, &session, 8, hide).await;
    let v: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(v["display"], serde_json::json!("none"), "the parent must compute display:none: {v}");
    assert_eq!(
        v["w"].as_f64(),
        Some(0.0),
        "W691A: classing the ANCESTOR must zero the descendant's stub box — a          non-zero width means the visibility answer went stale behind the          memo: {v}"
    );
    assert_eq!(v["h"].as_f64(), Some(0.0), "the hidden subtree's box height must be 0: {v}");

    // Un-classing must restore the box (no permanent poisoning). `innerText`
    // first: it rebuilds the document's inline-visibility map (the hidden-only
    // oracle the stub consults), so this step cannot be held down by a stale
    // map entry — only the stub memo is under test.
    let show = r#"(() => {
        const p = document.getElementById('p');
        const k = document.getElementById('k');
        p.className = '';
        void document.body.innerText;
        return JSON.stringify({ w: k.offsetWidth, display: getComputedStyle(p).display });
    })()"#;
    let v = eval_value(&mut ws, &session, 9, show).await;
    let v: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_ne!(v["display"], serde_json::json!("none"), "the parent must be visible again: {v}");
    assert!(
        v["w"].as_f64().unwrap_or(0.0) > 0.0,
        "W691A: un-classing the ancestor must restore the descendant's box: {v}"
    );
}
