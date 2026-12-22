//! REALM DIFF probe — the per-frame-realms acceptance gate (readme.md §16).
//! Every `<iframe>` gets a REAL QuickJS context on the target's runtime, so
//! `contentWindow` is the frame's genuine global object. The retired
//! single-realm Proxy emulation COULD NOT produce the key assertion: an object
//! created inside the frame is NOT an `instanceof` the PARENT realm's
//! `Object` (cross-realm identity), yet its properties are still readable
//! across the realm boundary.
//!
//! Realms Phase 3 retired the `KYVELIX_REAL_REALMS` opt-out, so every probe is
//! now SINGLE-MODE: the two-mode (flag-ON pass / flag-OFF fail) assertions were
//! collapsed to the realms-ON outcome, which is the only outcome. This test
//! boots a real CdpServer, loads a `data:` page whose iframe `srcdoc` script
//! sets `window.__frameMarker`, and asserts the cross-realm identity from the
//! parent.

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

/// Send a CDP command (optionally session-scoped) and read until the response
/// with the matching id.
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

/// Evaluate an expression in the page (session-scoped) and return its value.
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
async fn frame_marker_is_cross_realm_not_parent_object() {
    let (_port, ws_url) = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();

    // Create + attach (flattened session) so Runtime/Page route to the target.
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

    // Enable Runtime + Page on the session.
    let _ = call(&mut ws, 3, "Runtime.enable", serde_json::json!({}), Some(&session)).await;
    let _ = call(&mut ws, 4, "Page.enable", serde_json::json!({}), Some(&session)).await;

    // A data: page with an iframe whose srcdoc script sets a frame marker.
    let page_html = r#"<html><body><iframe id="f" srcdoc="<script>window.__frameMarker={x:1};window.__frameMarker.y=2;window.__frameFn=function(){return 7};</script>"></iframe></body></html>"#;
    let data_url = format!("data:text/html,{}", pct(page_html));

    let nav = call(&mut ws, 5, "Page.navigate", serde_json::json!({ "url": data_url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "Page.navigate error: {nav}");

    // ---- The KEY real-realm assertions ----
    // (1) The frame marker is NOT an instanceof the PARENT realm's Object.
    //     The single-realm Proxy emulation shares the parent's Object, so it
    //     would report `true` here — this is the assertion it cannot pass.
    assert_eq!(
        eval_value(&mut ws, &session, 6, "frames[0].__frameMarker instanceof Object").await,
        serde_json::json!(false),
        "REALM DIFF: frames[0].__frameMarker must NOT be instanceof the parent Object"
    );

    // (2) The property is still readable across the realm boundary.
    assert_eq!(
        eval_value(&mut ws, &session, 7, "frames[0].__frameMarker.x").await,
        serde_json::json!(1),
        "frame marker x must be readable across the realm boundary"
    );

    // (3) Positive control: it IS an instanceof the FRAME realm's Object.
    assert_eq!(
        eval_value(&mut ws, &session, 8, "frames[0].__frameMarker instanceof frames[0].Object").await,
        serde_json::json!(true),
        "same-realm (frame) instanceof must hold"
    );

    // (4) A frame-realm method executes in the frame realm.
    assert_eq!(
        eval_value(&mut ws, &session, 9, "frames[0].__frameFn()").await,
        serde_json::json!(7),
        "frame-realm method must execute in the frame realm"
    );

    // (5) contentWindow is the frame's real global (window === globalThis).
    assert_eq!(
        eval_value(&mut ws, &session, 10, "frames[0].window === frames[0]").await,
        serde_json::json!(true),
        "contentWindow must be the frame's real global"
    );

    // (6) contentDocument is a real object distinct from the parent document.
    assert_eq!(
        eval_value(&mut ws, &session, 11, "frames[0].document !== document && frames[0].document.nodeType === 9").await,
        serde_json::json!(true),
        "contentDocument must be a real frame document distinct from the parent's"
    );
}

/// Boot a fresh target, attach a flattened session, enable Runtime+Page, and
/// navigate to `data_url`. Returns the session id so the caller can drive the
/// rest via `call`/`eval_value` (command ids 6+ are free). Shared by the Phase-2
/// probes below.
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

// ---------------------------------------------------------------------------
// Realms Phase 2 probes (readme.md §16). One per Phase-2 item. Each asserts a
// cross-realm property that ONLY holds with real per-frame realms. Realms
// Phase 3 retired the `KYVELIX_REAL_REALMS` opt-out (and the single-realm Proxy
// emulation with it), so these probes are SINGLE-MODE: they used to run each
// page twice — once flag-OFF (where `frames[0] === window`, so the "different
// realm" half was false → the probe failed) and once flag-ON (passed) — and now
// assert only the realms-ON outcome, which is the only outcome. The existing
// `frame_marker_is_cross_realm_not_parent_object` probe above stays green.
// ---------------------------------------------------------------------------

/// Boot a fresh server (real per-frame realms are unconditional), load
/// `data_url`, and return the value of `expr`.
async fn probe_eval(data_url: &str, expr: &str) -> serde_json::Value {
    let (_port, ws_url) = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let session = attach_and_navigate(&mut ws, data_url).await;
    let v = eval_value(&mut ws, &session, 6, expr).await;
    v
}

/// Item 1 — cross-realm element-creation realm selection (WPT
/// create-element-realm-after-adoption): an element created in the FRAME realm,
/// adopted into the parent document, then given a child via innerHTML — the
/// child must carry the PARENT (node-document) realm's interface, not the
/// frame's.
#[tokio::test]
async fn cross_realm_element_creation_after_adoption() {
    let page_html = r#"<html><body><iframe id="f" srcdoc="<script>window.__ok=1;</script>"></iframe><script>
        var inner = frames[0];
        var host = inner.document.createElement('div');
        document.body.appendChild(host);
        host.innerHTML = '<p></p>';
        var p = host.querySelector('p');
        window.__probe1 = (p instanceof HTMLParagraphElement) && !(p instanceof inner.HTMLParagraphElement) && (p.ownerDocument === document);
    </script></body></html>"#;
    let data_url = format!("data:text/html,{}", pct(page_html));
    let expr = "window.__probe1 === true";
    assert_eq!(
        probe_eval(&data_url, expr).await,
        serde_json::json!(true),
        "REALM DIFF item1: a child parsed into an adopted host must use the node-document (parent) realm, not the frame realm"
    );
}

/// Item 2 — frame-context lifecycle (WPT event-listener-not-fully-active-target):
/// removing the iframe tears down the REAL frame realm — the dispatcher clears
/// the frame global's `_kyFrameActive` marker and a listener on the frame's
/// (now not-fully-active) EventTarget is skipped.
#[tokio::test]
async fn frame_teardown_marks_not_fully_active() {
    let page_html = r#"<html><body><iframe id="f" srcdoc="<script>parent.__ft = new EventTarget(); parent.__ft.addEventListener('ping', function(){ parent.__fr = true; });</script>"></iframe><script>
        window.__fr = false;
        var inner = frames[0];
        var frame = document.getElementById('f');
        frame.remove();
        try { window.__ft.dispatchEvent(new Event('ping')); } catch (e) {}
        window.__probe2 = (inner._kyFrameActive === false) && (window.__fr === false);
    </script></body></html>"#;
    let data_url = format!("data:text/html,{}", pct(page_html));
    let expr = "window.__probe2 === true";
    assert_eq!(
        probe_eval(&data_url, expr).await,
        serde_json::json!(true),
        "REALM DIFF item2: removing the iframe must tear down the real frame realm (_kyFrameActive===false) and skip its not-fully-active listeners"
    );
}

/// Item 3 — cross-realm callback error realm (WPT
/// TreeWalker-acceptNode-filter-cross-realm): a NodeFilter that is a FRAME-realm
/// object whose acceptNode is a revoked proxy — the TypeError raised by
/// `walker.firstChild()` must be the FILTER realm's TypeError, not the caller's.
#[tokio::test]
async fn cross_realm_filter_error_uses_filter_realm() {
    let page_html = r#"<html><body><p></p><iframe id="f" srcdoc="<script>window.__ok=1;</script>"></iframe><script>
        var inner = frames[0];
        var filter = new inner.Object();
        var rev = Proxy.revocable(function(){}, {});
        rev.revoke();
        filter.acceptNode = rev.proxy;
        var walker = document.createTreeWalker(document.body, 1, filter);
        var err = null;
        try { walker.firstChild(); } catch (e) { err = e; }
        window.__probe3 = (err !== null) && (err instanceof inner.TypeError) && !(err instanceof TypeError);
    </script></body></html>"#;
    let data_url = format!("data:text/html,{}", pct(page_html));
    let expr = "window.__probe3 === true";
    assert_eq!(
        probe_eval(&data_url, expr).await,
        serde_json::json!(true),
        "REALM DIFF item3: a cross-realm NodeFilter's error must be the FILTER realm's TypeError, not the caller's"
    );
}

/// Agent-B task-1 DIAGNOSTIC (temporary): under real realms, does
/// `contentWindow.eval(code)` run in the FRAME realm, and does
/// `window.frameElement` resolve to the iframe element there? The Observable
/// window tests call `contentWin.eval(...)` then `window.frameElement.remove()`
/// inside it; a null frameElement there is the regression root cause.
#[tokio::test]
async fn frame_eval_realm_and_frameelement_probe() {
    let page_html = r#"<html><body><iframe id="f" srcdoc="<script>window.__ok=1;</script>"></iframe></body></html>"#;
    let data_url = format!("data:text/html,{}", pct(page_html));
    // __ok is set by the srcdoc script IN the frame realm; if contentWindow.eval
    // runs in the frame realm it observes __ok===1, else undefined.
    let expr = "frames[0].eval(\"JSON.stringify({ok: (typeof window.__ok), fe: (window.frameElement === null ? 'NULL' : window.frameElement.tagName), active: (typeof window._kyFrameActive)})\")";
    let v = probe_eval(&data_url, expr).await;
    eprintln!("AGENTB_PROBE frame_eval: {}", v);
}

// ---------------------------------------------------------------------------
// KYVELIX-AGENTB per-realm element classes (realms Phase 2 completion) —
// WPT dom/events/event-listener-not-fully-active-adopted-node subtest 1 sanity
// check: `element instanceof HTMLDivElement === false` for an element created
// in an iframe's realm. The dom spec "create an element" binds an element's
// interface class to the realm it was CREATED in; adopting it into another
// document re-stamps the node document but must NOT change the class. So the
// adopted element is NOT an `instanceof` the PARENT realm's HTMLDivElement,
// yet IS an `instanceof` the FRAME realm's. (The retired single-realm Proxy
// emulation shared one class per tag across realms, so the element WAS
// `instanceof` the parent's HTMLDivElement → the probe was false.)
// ---------------------------------------------------------------------------

/// KYVELIX-AGENTB item 4 — an element created in a FRAME realm keeps its
/// CREATION-realm interface class after being ADOPTED into the parent document.
#[tokio::test]
async fn adopted_element_keeps_creation_realm_class() {
    let page_html = r#"<html><body><iframe id="f" srcdoc="<script>window.__ok=1;</script>"></iframe><script>
        var inner = frames[0];
        var el = inner.document.createElement('div');
        document.body.appendChild(el);
        window.__probe4 = !(el instanceof HTMLDivElement) && (el instanceof inner.HTMLDivElement) && (el.ownerDocument === document) && (el.tagName === 'DIV');
    </script></body></html>"#;
    let data_url = format!("data:text/html,{}", pct(page_html));
    let expr = "window.__probe4 === true";
    assert_eq!(
        probe_eval(&data_url, expr).await,
        serde_json::json!(true),
        "REALM DIFF item4: an element created in a frame realm and adopted into the parent keeps its creation-realm class — NOT instanceof the parent HTMLDivElement, but IS instanceof the frame HTMLDivElement"
    );
}

/// KYVELIX-AGENTB (realms Phase 3 validation) probe 6 — the sandboxed-frame
/// scripting flag must reach the frame realm's tokenizer. A frame with
/// `sandbox="allow-same-origin"` (NO allow-scripts) parses its document with
/// scripting DISABLED, so `<noscript>` content parses as MARKUP ("in head
/// noscript" mode) — noscript.firstChild is the `<style>` element, not a
/// rawtext Text node (WPT html/syntax/parsing/inhead-noscript-head). This is
/// a regression guard for the frame-realm load path
/// (`__kyvelix_load_document`'s `__kyIsFrameRealm` branch): the viewport
/// wrapper around `__kyvelix_load_document` once dropped the 4th `scripting`
/// argument, silently forcing scripting=true for every frame realm. The
/// assertion holds in every mode (the emulation always forwarded it too).
#[tokio::test]
async fn frame_scripting_flag_reaches_frame_tokenizer() {
    let page_html = r#"<html><body><script>
        var iframe = document.createElement("iframe");
        iframe.srcdoc = "<!DOCTYPE html><head><noscript><head><style></style>";
        iframe.sandbox = "allow-same-origin";
        document.body.appendChild(iframe);
        var ns = iframe.contentDocument.querySelector("noscript");
        window.__probe6 = !!ns && !!ns.firstChild && ns.firstChild.nodeType === 1 && ns.firstChild.nodeName === "STYLE";
    </script></body></html>"#;
    let data_url = format!("data:text/html,{}", pct(page_html));
    let expr = "window.__probe6 === true";
    assert_eq!(
        probe_eval(&data_url, expr).await,
        serde_json::json!(true),
        "a sandboxed frame realm (no allow-scripts) must parse <noscript> as markup — the scripting flag must survive the viewport wrapper around __kyvelix_load_document"
    );
}

/// KYVELIX-AGENTB (realms Phase 3 validation) probe 7 — a mid-parse frame
/// script's `document.body` must be the body the FINAL tree keeps, so nodes
/// the script appends there survive the parse (WPT
/// html/syntax/parsing/foster-parenting-into-template-element asserts
/// `tmpl.parentNode === contentDocument.body`). The frame realm's document
/// must start CLEAN: the dom prelude's "empty initial document" load once
/// pre-seeded an about:blank tree into every frame realm, so the mid-parse
/// body getter resolved the DEFAULT tree's body and the real load orphaned
/// it (assembleDoc synthesized a fresh empty tree; the post-parse _liveBody
/// merge never ran). The emulation also parsed into a fresh makeDocument.
#[tokio::test]
async fn frame_midparse_body_identity_survives_load() {
    let page_html = r##"<html><body><script>
        var iframe = document.createElement("iframe");
        iframe.srcdoc = '<table><tr><script>window.tmpl = document.createElement("template");document.body.appendChild(window.tmpl);window.tmpl.appendChild(document.querySelector("table"));<\/script><b id="fostered">x</b>FOSTERTEXT';
        document.body.appendChild(iframe);
        var inner = iframe.contentWindow, fdoc = iframe.contentDocument;
        var tmpl = inner.tmpl;
        window.__probe7 = !!(tmpl && tmpl.parentNode === fdoc.body && fdoc.body.contains(tmpl)
            && tmpl.querySelector("table")
            && tmpl.content && tmpl.content.querySelector("#fostered"));
    </script></body></html>"##;
    let data_url = format!("data:text/html,{}", pct(page_html));
    let expr = "window.__probe7 === true";
    assert_eq!(
        probe_eval(&data_url, expr).await,
        serde_json::json!(true),
        "a real frame realm must start from a CLEAN document — the prelude's default about:blank tree must not collide with the frame's real load (mid-parse body identity + foster redirect into template contents)"
    );
}

/// KYVELIX-AGENTB (realms Phase 3 validation) probe 8 — about:blank frame
/// realms (no src/srcdoc) must have a LOADED document synchronously after
/// insertion (the html spec insertion steps run to completion within the
/// mutation), and NESTED frames (an iframe appended into a frame realm's
/// document) must initialize too — the per-realm `__kyFrameSeq` counters are
/// independent, so nested frameIds must not collide in the shared Rust map
/// (a collision replaces the parent realm's map entry). Regression guard for
/// WPT Node-isConnected ("cannot read property 'appendChild' of null").
#[tokio::test]
async fn about_blank_frame_realms_load_synchronously() {
    let page_html = r##"<html><body><script>
        var iframe = document.createElement("iframe");
        document.body.appendChild(iframe);
        var fdoc = iframe.contentDocument;
        window.__probe8 = {};
        try {
            window.__probe8.hasDoc = !!fdoc;
            window.__probe8.hasBody = !!(fdoc && fdoc.body);
            window.__probe8.bodyName = fdoc && fdoc.body ? fdoc.body.localName : null;
            window.__probe8.docEl = fdoc && fdoc.documentElement ? fdoc.documentElement.localName : null;
            // Nested: an iframe appended INTO the frame realm's document.
            var inner = iframe.contentWindow;
            var iframe2 = document.createElement("iframe");
            fdoc.body.appendChild(iframe2);
            var fdoc2 = iframe2.contentDocument;
            window.__probe8.nestedHasDoc = !!fdoc2;
            window.__probe8.nestedHasBody = !!(fdoc2 && fdoc2.body);
            window.__probe8.nestedIsRealRealm = !!(iframe2.contentWindow && (iframe2.contentWindow[Symbol.for('kyvelix.internal')]||{}).__kyIsFrameRealm);
            window.__probe8.nestedIsMainDoc = fdoc2 ? fdoc2._isMainDoc === true : null;
            window.__probe8.nestedDocType = fdoc2 ? String(fdoc2._docType) : null;
            window.__probe8.nestedDocKids = fdoc2 ? fdoc2.childNodes.length : -1;
            window.__probe8.nestedReadyState = fdoc2 ? String(fdoc2.readyState) : null;
            window.__probe8.nestedUrl = fdoc2 ? String(fdoc2._url) : null;
            window.__probe8.nestedFrameId = iframe2._frameId || null;
            window.__probe8.parentStillHasBody = !!iframe.contentDocument.body;
            window.__probe8.sameBody = iframe.contentDocument.body === fdoc.body;
        } catch (e) { window.__probe8.err = String(e && e.stack || e); }
        window.__probe8.ok = !!(window.__probe8.hasBody && window.__probe8.nestedHasBody
            && window.__probe8.nestedIsRealRealm && window.__probe8.parentStillHasBody && window.__probe8.sameBody);
    </script></body></html>"##;
    let data_url = format!("data:text/html,{}", pct(page_html));
    let expr = "JSON.stringify(window.__probe8)";
    let v = probe_eval(&data_url, expr).await;
    eprintln!("AGENTB_PHASE3 about-blank diag: {}", v);
    let parsed: serde_json::Value = serde_json::from_str(v.as_str().unwrap_or("{}")).unwrap_or_default();
    assert_eq!(
        parsed.get("ok").and_then(|o| o.as_bool()).unwrap_or(false),
        true,
        "about:blank frame realms must load synchronously (body present) and nested frames must initialize without clobbering the parent realm's map entry: {v}"
    );
}

/// KYVELIX-AGENTB (realms Phase 3 validation) probe 9 — a REAL frame realm's
/// `location.href = url` must NAVIGATE its iframe (beforeunload fires on the
/// old realm, the new URL loads). WPT event-global-is-still-set-when-coercing-
/// beforeunload-result drives exactly this. Diagnostic + regression guard.
#[tokio::test]
async fn frame_location_href_navigates() {
    let page_html = r##"<html><body><script>
        var iframe = document.createElement("iframe");
        iframe.srcdoc = '<script>window.onbeforeunload = function() { parent.__buFired = true; return "x"; };parent.__frameLoc = window.location;parent.__frameWin = window;<\/script>';
        document.body.appendChild(iframe);
        window.__probe9 = {};
        try {
            var inner = iframe.contentWindow;
            // The frame realm's location must be a NAVIGATING accessor.
            __probe9.parentHook = typeof (inner.parent[Symbol.for('kyvelix.internal')]||{}).__kyvelix_navigate_frame;
            __probe9.topHook = typeof (inner.top[Symbol.for('kyvelix.internal')]||{}).__kyvelix_navigate_frame;
            __probe9.hasFrameElement = typeof inner.frameElement;
            __probe9.parentIsTop = inner.parent === inner.top;
            __probe9.navOk = (window[Symbol.for('kyvelix.internal')]||{}).__kyNavOk || 0;
            __probe9.navErr = (window[Symbol.for('kyvelix.internal')]||{}).__kyNavErr || null;
            __probe9.locHref = String(inner.location.href);
            __probe9.docUrl = String(inner.document._url);
            var d = Object.getOwnPropertyDescriptor(inner.location, 'href');
            __probe9.hrefIsAccessor = !!(d && d.get && d.set);
            __probe9.buFiredBefore = !!window.__buFired;
            inner.location.href = 'about:blank';
            __probe9.buFiredAfter = !!window.__buFired;
        } catch (e) { __probe9.err = String(e && e.stack || e); }
        __probe9.ok = !!(__probe9.hrefIsAccessor && !__probe9.buFiredBefore && __probe9.buFiredAfter);
    </script></body></html>"##;
    let data_url = format!("data:text/html,{}", pct(page_html));
    let expr = "(globalThis[Symbol.for('kyvelix.internal')].__kyvelix_pump_timers ? globalThis[Symbol.for('kyvelix.internal')].__kyvelix_pump_timers() : 0), window.__probe9.navOk = globalThis[Symbol.for('kyvelix.internal')].__kyNavOk || 0, window.__probe9.navErr = globalThis[Symbol.for('kyvelix.internal')].__kyNavErr || null, window.__probe9.buFiredAfter = !!window.__buFired, window.__probe9.ok = !!(window.__probe9.hrefIsAccessor && window.__probe9.buFiredAfter && !window.__probe9.buFiredBefore), JSON.stringify(window.__probe9)";
    let v = probe_eval(&data_url, expr).await;
    eprintln!("AGENTB_PHASE3 nav diag: {}", v);
    let parsed: serde_json::Value = serde_json::from_str(v.as_str().unwrap_or("{}")).unwrap_or_default();
    assert_eq!(
        parsed.get("ok").and_then(|o| o.as_bool()).unwrap_or(false),
        true,
        "a frame realm's location.href must navigate (deferred): {v}"
    );
}

/// KYVELIX-AGENTB (realms Phase 3, R5) — regression guard for the dead
/// `_kyGlobal` / `_kyOwnerWin` document-stamp pair deleted in step 6. A
/// document built by a FRAME realm's `implementation.createHTMLDocument()` is
/// frameless (no browsing context), so `__kyRealmWin` cannot resolve it via
/// `defaultView`; the deleted pair used to stamp the creation realm onto it.
/// Under real realms the factory route (`__kyCallDocFactory`) mints the
/// frameless document IN the frame realm instead, so an element created in it
/// and ADOPTED into the parent keeps the FRAME realm's interface class (dom
/// spec "create an element" binds the class to the node document's realm): it
/// is NOT an `instanceof` the parent's `HTMLDivElement`, yet IS an `instanceof`
/// the frame realm's. Pins the outcome so deleting the stamp pair cannot
/// silently re-root the element to the main realm.
#[tokio::test]
async fn frameless_document_keeps_creation_realm_class() {
    let page_html = r#"<html><body><iframe id="f" srcdoc="<script>window.__ok=1;</script>"></iframe><script>
        var inner = frames[0];
        var fdoc = inner.document.implementation.createHTMLDocument();
        var el = fdoc.createElement('div');
        document.body.appendChild(el);
        window.__probeR5 = {
            notParentClass: !(el instanceof HTMLDivElement),
            isFrameClass: (el instanceof inner.HTMLDivElement),
            ownerIsParent: (el.ownerDocument === document),
            tagName: String(el.tagName),
            fdocIsFrameless: (fdoc !== document),
            fdocNoView: (fdoc.defaultView === null),
            fdocNodeType: fdoc.nodeType
        };
        window.__probeR5.ok = window.__probeR5.notParentClass && window.__probeR5.isFrameClass
            && window.__probeR5.ownerIsParent && window.__probeR5.tagName === 'DIV'
            && window.__probeR5.fdocIsFrameless && window.__probeR5.fdocNoView;
    </script></body></html>"#;
    let data_url = format!("data:text/html,{}", pct(page_html));
    let (_port, ws_url) = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let session = attach_and_navigate(&mut ws, &data_url).await;
    let v = eval_value(&mut ws, &session, 6, "JSON.stringify(window.__probeR5)").await;
    eprintln!("AGENTB_PHASE3 R5 frameless-doc realm diag: {}", v);
    let parsed: serde_json::Value = serde_json::from_str(v.as_str().unwrap_or("{}")).unwrap_or_default();
    assert_eq!(
        parsed.get("ok").and_then(|o| o.as_bool()).unwrap_or(false),
        true,
        "R5: an element created in a frame realm's frameless createHTMLDocument and adopted into the parent must keep the FRAME realm's class (NOT instanceof the parent HTMLDivElement, IS instanceof the frame realm's) — the _kyGlobal/_kyOwnerWin stamp pair is dead under real realms: {v}"
    );
}

/// KYVELIX-AGENTB item 5 — GC/teardown safety: the adopted element's
/// creation-realm class prototype must SURVIVE the frame realm being torn down
/// (iframe removed → `__kyvelix_destroy_frame_context` drops the context). The
/// frame realm's intrinsics stay alive while the page holds frame objects — the
/// adopted element's proto chain keeps the frame HTMLDivElement.prototype
/// reachable on the shared runtime GC heap (jsrt cross_context_frame_drop_
/// adoption) — so `el instanceof FrameDiv` still holds after teardown, with no
/// dangling cross-realm prototype.
#[tokio::test]
async fn adopted_element_class_survives_frame_teardown() {
    let page_html = r#"<html><body><iframe id="f" srcdoc="<script>window.__ok=1;</script>"></iframe><script>
        var inner = frames[0];
        var FrameDiv = inner.HTMLDivElement;
        var el = inner.document.createElement('div');
        document.body.appendChild(el);
        document.getElementById('f').remove();
        window.__probe5 = !(el instanceof HTMLDivElement) && (el instanceof FrameDiv) && (el.ownerDocument === document) && (el.tagName === 'DIV');
    </script></body></html>"#;
    let data_url = format!("data:text/html,{}", pct(page_html));
    let expr = "window.__probe5 === true";
    assert_eq!(
        probe_eval(&data_url, expr).await,
        serde_json::json!(true),
        "REALM DIFF item5: the adopted element's creation-realm class survives frame teardown (shared GC heap keeps the prototype reachable via the element's proto chain)"
    );
}
