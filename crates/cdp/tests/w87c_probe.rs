//! KYVELIX-W87C debug probe (Agent C, wave 87): drives the scrolling shim
//! directly over CDP to diagnose the w85c scroll/wheel/scrollend cluster.
//! Scratch diagnostics — not a gate.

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
    if resp.get("error").is_some() || resp["result"].get("exceptionDetails").is_some() {
        panic!("eval error for `{expr}`: {resp}");
    }
    resp["result"]["result"]["value"].clone()
}

async fn boot(html: &str) -> (
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    String,
) {
    let (_port, ws_url) = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let v = call(&mut ws, 1, "Target.createTarget", serde_json::json!({ "url": "about:blank" }), None).await;
    let target_id = v["result"]["targetId"].as_str().expect("targetId").to_string();
    let v = call(&mut ws, 2, "Target.attachToTarget", serde_json::json!({ "targetId": target_id, "flatten": true }), None).await;
    let session = v["result"]["sessionId"].as_str().expect("sessionId").to_string();
    let _ = call(&mut ws, 3, "Runtime.enable", serde_json::json!({}), Some(&session)).await;
    let _ = call(&mut ws, 4, "Page.enable", serde_json::json!({}), Some(&session)).await;
    let data_url = format!("data:text/html,{}", pct(html));
    let nav = call(&mut ws, 5, "Page.navigate", serde_json::json!({ "url": data_url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "Page.navigate error: {nav}");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    (ws, session)
}

#[tokio::test]
async fn w87c_probe_scrolling() {
    // ---- Probe 1: wheel-transaction hit test (wheel-event-transactions-basic) ----
    let html = r#"<!DOCTYPE HTML><html><head><style>
body { margin: 0; padding: 0; height: 200vh; }
.spacer { width: 100%; height: 25px; padding: 0; margin: 0; }
#scrollableDiv { width: 100%; height: 500px; overflow: scroll; }
#innerDiv { width: 100%; height: 4000px; }
</style></head><body>
<div id="firstRootSpacer" class="spacer"></div>
<div id="secondRootSpacer" class="spacer"></div>
<div id="scrollableDiv"><div id="innerDiv">
<div id="firstInnerSpacer" class="spacer"></div>
<div id="secondInnerSpacer" class="spacer"></div>
</div></div>
</body></html>"#;
    let (mut ws, session) = boot(html).await;
    let mut id = 10i64;
    let expr = r#"(function(){
      var out = {};
      out.hit_40_2 = (function(){ var e = globalThis[Symbol.for('kyvelix.internal')].__kyvelix_hit_test(40, 2); return e ? (e.id || e.localName) : 'null'; })();
      out.hit_40_27 = (function(){ var e = globalThis[Symbol.for('kyvelix.internal')].__kyvelix_hit_test(40, 27); return e ? (e.id || e.localName) : 'null'; })();
      out.hit_40_60 = (function(){ var e = globalThis[Symbol.for('kyvelix.internal')].__kyvelix_hit_test(40, 60); return e ? (e.id || e.localName) : 'null'; })();
      var f = document.getElementById('firstRootSpacer');
      var r = f.getBoundingClientRect();
      out.spacerRect = [r.x, r.y, r.width, r.height];
      var b = document.body.getBoundingClientRect();
      out.bodyRect = [b.x, b.y, b.width, b.height];
      out.viewport = [window.innerWidth, window.innerHeight];
      out.docScrollH = document.documentElement.scrollHeight;
      out.bodyScrollH = document.body.scrollHeight;
      return JSON.stringify(out);
    })()"#;
    let v = eval_value(&mut ws, &session, id, expr).await;
    id += 1;
    println!("PROBE1 hit-test: {}", v.as_str().unwrap());

    // ---- Probe 2: viewport scrollend via window.scrollTo ----
    let expr = r#"(function(){
      window.__log = [];
      document.addEventListener('scroll', function(e){ __log.push('doc:scroll:' + (e.target && e.target.nodeName)); });
      document.addEventListener('scrollend', function(e){ __log.push('doc:scrollend:' + (e.target && e.target.nodeName) + ':bubbles=' + e.bubbles); });
      window.addEventListener('scroll', function(e){ __log.push('win:scroll:' + (e.target && e.target.nodeName)); });
      window.addEventListener('scrollend', function(e){ __log.push('win:scrollend:' + (e.target && e.target.nodeName)); });
      window.scrollTo(0, 100);
      return 'armed scrollY=' + window.scrollY;
    })()"#;
    let v = eval_value(&mut ws, &session, id, expr).await;
    id += 1;
    println!("PROBE2 arm: {}", v.as_str().unwrap());
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let v = eval_value(&mut ws, &session, id, "JSON.stringify({log: window.__log, scrollY: window.scrollY, scrollTop: document.scrollingElement.scrollTop})").await;
    id += 1;
    println!("PROBE2 after pump: {}", v.as_str().unwrap());

    // ---- Probe 3: wheel chain from element scroller to viewport ----
    let expr = r#"(function(){
      window.__log = [];
      var td = document.getElementById('scrollableDiv');
      td.scrollTo(0, 3500); // scroll inner div to bottom (max = 4000-500=3500)
      var st = td.scrollTop;
      td.dispatchEvent(new WheelEvent('wheel', { bubbles: true, cancelable: true, composed: true, deltaX: 0, deltaY: 225, deltaMode: 0, clientX: 40, clientY: 60 }));
      return JSON.stringify({tdScrollTop: td.scrollTop, docScrollY: window.scrollY, maxDoc: document.documentElement.scrollHeight - window.innerHeight});
    })()"#;
    let v = eval_value(&mut ws, &session, id, expr).await;
    id += 1;
    println!("PROBE3 wheel chain: {}", v.as_str().unwrap());
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let v = eval_value(&mut ws, &session, id, "JSON.stringify({log: window.__log, scrollY: window.scrollY, tdScrollTop: document.getElementById('scrollableDiv').scrollTop})").await;
    id += 1;
    println!("PROBE3 after pump: {}", v.as_str().unwrap());

    // ---- Probe 3b: introspection ----
    let expr = r#"(function(){
      var out = {};
      var de = document.documentElement;
      out.deScrollTopDesc = JSON.stringify(Object.getOwnPropertyDescriptor(de, 'scrollTop') || null, function(k,v){ return typeof v === 'function' ? 'fn' : v; });
      out.protoScrollTop = !!Object.getOwnPropertyDescriptor(Object.getPrototypeOf(de), 'scrollTop');
      out.winScrollYDesc = JSON.stringify(Object.getOwnPropertyDescriptor(window, 'scrollY') || null, function(k,v){ return typeof v === 'function' ? 'fn' : v; });
      out.winScrollToType = typeof window.scrollTo;
      out.winScrollToSrc = String(window.scrollTo).slice(0, 120);
      out.defaultViewIsWindow = (document.defaultView === window);
      out.deClientHeight = de.clientHeight;
      out.deScrollHeight = de.scrollHeight;
      out.innerH = window.innerHeight;
      window.scrollTo(0, 100);
      out.afterScrollY = window.scrollY;
      out.afterDeScrollTop = de.scrollTop;
      var reg = globalThis[Symbol.for('kyvelix.internal')];
      out.regScroll = JSON.stringify(reg.__kyScroll || null);
      out.deOwnScroll = JSON.stringify(de.__kyScroll || null);
      de.scrollTop = 150;
      out.afterSetDeScrollTop = de.scrollTop;
      out.regScroll2 = JSON.stringify(reg.__kyScroll || null);
      out.deOwnScroll2 = JSON.stringify(de.__kyScroll || null);
      return JSON.stringify(out);
    })()"#;
    let v = eval_value(&mut ws, &session, id, expr).await;
    id += 1;
    println!("PROBE3b introspect: {}", v.as_str().unwrap());

    // ---- Probe 3c: proto chain walk for scrollTop ----
    let expr = r#"(function(){
      var out = {};
      var de = document.documentElement;
      var reg = globalThis[Symbol.for('kyvelix.internal')];
      var P = reg.__kyvelix_kel_proto;
      out.kelHasScrollTop = !!(P && Object.getOwnPropertyDescriptor(P, 'scrollTop'));
      out.inDe = ('scrollTop' in de);
      var chain = [];
      var o = de;
      while (o) { chain.push((o === P ? 'KEL_PROTO' : (o.constructor && o.constructor.name) || '?') + (Object.getOwnPropertyDescriptor(o, 'scrollTop') ? '+scrollTop' : '')); o = Object.getPrototypeOf(o); }
      out.chain = chain.slice(0, 8);
      // call the KEl setter explicitly
      if (P && Object.getOwnPropertyDescriptor(P, 'scrollTop')) {
        try { Object.getOwnPropertyDescriptor(P, 'scrollTop').set.call(de, 150); out.explicitSet = 'ok'; } catch (e) { out.explicitSet = 'ERR ' + e; }
      }
      out.regScroll3 = JSON.stringify(reg.__kyScroll || null);
      out.scrollY3 = window.scrollY;
      return JSON.stringify(out);
    })()"#;
    let v = eval_value(&mut ws, &session, id, expr).await;
    id += 1;
    println!("PROBE3c protochain: {}", v.as_str().unwrap());

    // ---- Probe 3d: window.scrollY getter source + scrollTo effect ----
    let expr = r#"(function(){
      var out = {};
      var reg = globalThis[Symbol.for('kyvelix.internal')];
      var d = Object.getOwnPropertyDescriptor(window, 'scrollY');
      out.scrollYGetSrc = d && d.get ? String(d.get).slice(0, 200) : 'none';
      var d2 = Object.getOwnPropertyDescriptor(window, 'pageYOffset');
      out.pageYGetSrc = d2 && d2.get ? String(d2.get).slice(0, 200) : 'none';
      out.docIsSame = (globalThis.document === window.document);
      out.docDefaultView = (document.defaultView === window);
      var de = document.documentElement;
      var P = reg.__kyvelix_kel_proto;
      Object.getOwnPropertyDescriptor(P, 'scrollTop').set.call(de, 150);
      out.regAfterSet = JSON.stringify(reg.__kyScroll);
      out.scrollYAfter = window.scrollY;
      out.pageYAfter = window.pageYOffset;
      window.scrollTo(0, 200);
      out.regAfterScrollTo = JSON.stringify(reg.__kyScroll);
      out.scrollYAfter2 = window.scrollY;
      // what does __kyViewportState see? emulate: doc.defaultView registry
      out.regOfDefaultView = JSON.stringify((document.defaultView[Symbol.for('kyvelix.internal')]||{}).__kyScroll || null);
      out.hasOwnKyScrollOnWin = Object.prototype.hasOwnProperty.call(window, '__kyScroll');
      return JSON.stringify(out);
    })()"#;
    let v = eval_value(&mut ws, &session, id, expr).await;
    id += 1;
    println!("PROBE3d win-getter: {}", v.as_str().unwrap());

    // ---- Probe 3e: window identity ----
    let expr = r#"(function(){
      var out = {};
      var S = Symbol.for('kyvelix.internal');
      out.winEqGlobal = (window === globalThis);
      out.selfEqGlobal = (self === globalThis);
      out.winRegEq = (window[S] === globalThis[S]);
      out.dvEqGlobal = (document.defaultView === globalThis);
      out.dvEqWin = (document.defaultView === window);
      out.winDesc = JSON.stringify(Object.getOwnPropertyDescriptor(globalThis, 'window') ? {w: typeof Object.getOwnPropertyDescriptor(globalThis,'window').value, g: !!Object.getOwnPropertyDescriptor(globalThis,'window').get} : null);
      out.topEq = (top === window);
      out.parentEq = (parent === window);
      return JSON.stringify(out);
    })()"#;
    let v = eval_value(&mut ws, &session, id, expr).await;
    id += 1;
    println!("PROBE3e identity: {}", v.as_str().unwrap());

    // ---- Probe 4: scrollTop setter on root (scrollend-for-scroll-attr-change) ----
    let expr = r#"(function(){
      window.__log = [];
      document.documentElement.scrollTop = 150;
      return 'set scrollTop=' + document.documentElement.scrollTop + ' scrollY=' + window.scrollY;
    })()"#;
    let v = eval_value(&mut ws, &session, id, expr).await;
    id += 1;
    println!("PROBE4 attr set: {}", v.as_str().unwrap());
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let v = eval_value(&mut ws, &session, id, "JSON.stringify({log: window.__log, scrollY: window.scrollY})").await;
    id += 1;
    println!("PROBE4 after pump: {}", v.as_str().unwrap());

    // ---- KYVELIX-W87C regression assertions ----
    // (a) the testdriver shim must resolve the hit test. KYVELIX-W767A: the
    // hook is no longer published by NAME on the window (that was a one-line
    // engine tell — `'__kyvelix_hit_test' in window`); jsrt's engine-extras
    // guard redirects the publication into the internal symbol registry, so
    // the supported lookup is the registry (the WPT shim's path).
    let v = eval_value(&mut ws, &session, id, r#"(function(){
      var f = globalThis.__kyvelix_hit_test;
      if (typeof f !== 'function') {
        var I = globalThis[Symbol.for('kyvelix.internal')];
        f = I && I.__kyvelix_hit_test;
      }
      if (typeof f !== 'function') return 'MISSING';
      var e = f(40, 2);
      return e ? (e.id || e.localName) : 'null';
    })()"#).await;
    id += 1;
    assert_eq!(v.as_str().unwrap(), "firstRootSpacer",
        "W87C: __kyvelix_hit_test must resolve (registry, W767A) and hit firstRootSpacer at (40,2)");
    // (a2) W763A `globals-no-leak`: the hook must not be reachable by name at
    // all — not via `in`, not via a property lookup.
    let v = eval_value(&mut ws, &session, id, r#"(function(){
      var byName = (typeof globalThis.__kyvelix_hit_test === 'function') ||
                   ('__kyvelix_hit_test' in globalThis) ||
                   (typeof globalThis.__kyTrustedDispatch === 'function') ||
                   ('__kyTrustedDispatch' in globalThis);
      return byName ? 'LEAKED' : 'clean';
    })()"#).await;
    id += 1;
    assert_eq!(v.as_str().unwrap(), "clean",
        "W763A globals-no-leak: the trusted-input hooks must not be reachable by name");
    // (b) window own props must NOT contain __kyvelix_hit_test (W82B invariant).
    let v = eval_value(&mut ws, &session, id,
        "Object.getOwnPropertyNames(globalThis).indexOf('__kyvelix_hit_test') >= 0 ? 'LEAKED' : 'clean'").await;
    id += 1;
    assert_eq!(v.as_str().unwrap(), "clean", "W87C: __kyvelix_hit_test must not be an own prop of globalThis");
    // (c) viewport scrollTo must stick and fire scroll+scrollend on document
    // (bubbling to window) after the timer pump.
    let v = eval_value(&mut ws, &session, id, r#"(function(){
      window.__log = [];
      document.addEventListener('scrollend', function(e){ __log.push('doc:scrollend'); });
      window.addEventListener('scrollend', function(e){ __log.push('win:scrollend'); });
      window.scrollTo(0, 50);
      return String(window.scrollY);
    })()"#).await;
    id += 1;
    assert_eq!(v.as_str().unwrap(), "50", "W87C: window.scrollTo(0,50) must set scrollY synchronously");
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let v = eval_value(&mut ws, &session, id,
        "JSON.stringify({log: window.__log, scrollY: window.scrollY})").await;
    id += 1;
    let s = v.as_str().unwrap().to_string();
    assert!(s.contains("doc:scrollend") && s.contains("win:scrollend") && s.contains("\"scrollY\":50"),
        "W87C: scroll+scrollend must fire on document and bubble to window; got {s}");
    // (d) body.onscrollend must NOT be forwarded to window (html spec
    // Window-reflecting set); window.onscrollend still is.
    let v = eval_value(&mut ws, &session, id, r#"(function(){
      var out = {};
      document.body.onscrollend = function(){};
      out.bodyIsWindow = (document.body.onscrollend === window.onscrollend);
      out.bodyOwn = (typeof document.body.onscrollend === 'function');
      window.onscrollend = function(){};
      out.winSet = (typeof window.onscrollend === 'function');
      out.bodyStillOwn = (typeof document.body.onscrollend === 'function') && (document.body.onscrollend !== window.onscrollend);
      document.body.onscrollend = null; window.onscrollend = null;
      return JSON.stringify(out);
    })()"#).await;
    id += 1;
    let s = v.as_str().unwrap().to_string();
    assert!(s.contains("\"bodyIsWindow\":false") && s.contains("\"bodyStillOwn\":true"),
        "W87C: body.onscrollend must stay on the body (not forwarded to window); got {s}");
}
