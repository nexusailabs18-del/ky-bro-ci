//! KYVELIX-W759A — prelude anti-detection surface regressions.
//!
//! Every fix in this wave lives in `crates/cdp/src/prelude.js` (shipped as the
//! embedded bytecode), so the tests drive the REAL prelude inside a real
//! QuickJS realm through the CDP server:
//!
//! 1. engine globals — no `__ky*` name may be an own property of `window`, be
//!    enumerable, or answer `in` (W752A found 7 on QuickJS / 9 on JSC via
//!    `Object.keys(window)` alone).
//! 2. `document.all` — Chrome's [[IsHTMLDDA]] trio: `typeof` "undefined",
//!    falsy, `== null`.
//! 3. interface identity — `navigator.constructor.name === "Navigator"`,
//!    `navigator instanceof Navigator`, the Chrome `Window` →
//!    `EventTarget` → `Object` chain, VisualViewport / MediaQueryList /
//!    Screen / Performance / Location / History.
//! 4. Audio/RTC — `new AudioContext().sampleRate` and `createDataChannel`
//!    exist and behave (the shells used to be missing/undefined).
//! 5. Notification / geolocation — `permission`/`maxActions`/`geolocation`.
//! 6. navigator primitives — usb/serial/hid/gpu/locks/wakeLock/presentation
//!    present and spec-shaped.
//! 7. UA computed style — the prelude's UA layer must equal the Rust one in
//!    `crates/css/src/ua.rs` (single source of truth, pinned here).
//! 8. Worker pump — owner→worker AND worker→owner messaging round-trip.
//!
//! Own test binary so it runs under `cargo test -p cdp -- --test-threads=1`
//! without env-flag leakage.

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
/// survives as a `data:` URL payload.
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

async fn nav_to<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>, data_url: &str) -> String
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
    let _ = call(ws, 3, "Runtime.enable", serde_json::json!({}), Some(&session)).await;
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

/// Boot a server, navigate to `data_url`, evaluate `expr`, return its value.
async fn boot_and_eval(data_url: &str, expr: &str) -> serde_json::Value {
    let ws_url = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let session = nav_to(&mut ws, data_url).await;
    eval_value(&mut ws, &session, 6, expr).await
}

const BLANK: &str = "<!doctype html><html><body><h1 id='h'>x</h1><div id='d'>x</div></body></html>";

fn blank_url() -> String {
    format!("data:text/html,{}", pct(BLANK))
}

// ---------------------------------------------------------------------------
// 1. engine globals
// ---------------------------------------------------------------------------

#[test]
fn w759a_no_engine_globals_are_discoverable() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let expr = r#"(() => {
            const names = ['__kyScriptMark','__kyParsePerfSpan','__kyDocOriginFor',
                '__kyResolveReferrerUrl','__kyCspReferrerPolicy','__kyI',
                '__kyNamedParseSyncVer','__kyTrustedDispatch','__kyvelix_hit_test',
                '__namedWinActive'];
            const own = Object.getOwnPropertyNames(window).filter(n => n.indexOf('__ky') === 0 || n === '__namedWinActive');
            const enm = Object.keys(window).filter(n => n.indexOf('__ky') === 0 || n === '__namedWinActive');
            // `__kyTrustedDispatch` / `__kyvelix_hit_test` are jsrt's
            // trusted-input hooks (installed before the prelude, deliberately
            // non-enumerable, on the Window prototype layer on QuickJS and as
            // non-configurable own props on JSC). They are NOT prelude-owned:
            // removing them needs a jsrt change, so they are excluded here and
            // reported as the residual of item 1.
            const jsrtHooks = ['__kyTrustedDispatch', '__kyvelix_hit_test'];
            const inw = names.filter(n => jsrtHooks.indexOf(n) < 0 && (n in window));
            return { own: own.sort(), enm: enm.sort(), inw: inw.sort() };
        })()"#;
        let v = boot_and_eval(&blank_url(), expr).await;
        assert_eq!(v["own"], serde_json::json!([]), "own __ky* props: {v}");
        assert_eq!(v["enm"], serde_json::json!([]), "enumerable __ky* props: {v}");
        assert_eq!(
            v["inw"],
            serde_json::json!([]),
            "`in window` must not answer for engine internals: {v}"
        );
    });
}

// ---------------------------------------------------------------------------
// 2. document.all
// ---------------------------------------------------------------------------

#[test]
fn w759a_document_all_matches_chrome_htmldda_trio() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let expr = r#"(() => {
            const a = document.all;
            return { typeof: typeof a, truthy: !!a, eqNull: a == null,
                     strictNull: a === null,
                     inDocument: 'all' in document,
                     desc: (() => { try {
                         let d = null, p = document;
                         while (p && !d) { d = Object.getOwnPropertyDescriptor(p, 'all'); p = Object.getPrototypeOf(p); }
                         return d ? [true, d.configurable] : null;
                     } catch (e) { return 'THROW'; } })() };
        })()"#;
        let v = boot_and_eval(&blank_url(), expr).await;
        assert_eq!(v["typeof"], serde_json::json!("undefined"), "{v}");
        assert_eq!(v["truthy"], serde_json::json!(false), "{v}");
        assert_eq!(v["eqNull"], serde_json::json!(true), "{v}");
        assert_eq!(v["strictNull"], serde_json::json!(false), "{v}");
        assert_eq!(v["inDocument"], serde_json::json!(true), "{v}");
        // The descriptor stays configurable (redefinable) — its exact
        // placement (own data slot on QuickJS vs the prototype accessor on
        // JSC) is a residual: the trio above is what detectors read.
        assert_eq!(v["desc"], serde_json::json!([true, true]), "{v}");
    });
}

// ---------------------------------------------------------------------------
// 3. interface identity
// ---------------------------------------------------------------------------

#[test]
fn w759a_interface_identity_matches_chrome() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let expr = r#"(() => {
            const t = v => { try { return [v.constructor && v.constructor.name,
                                         Object.prototype.toString.call(v)]; }
                             catch (e) { return ['THROW', 'THROW']; } };
            const chain = [];
            let p = Object.getPrototypeOf(window);
            for (let i = 0; i < 6 && p; i++) { chain.push(p.constructor && p.constructor.name); p = Object.getPrototypeOf(p); }
            return { nav: t(navigator), vv: t(window.visualViewport),
                     // A comma list: fp's geometry fast path only answers
                     // single device/viewport queries and returns a PLAIN
                     // object for those (fp-owned residual), delegating the
                     // rest to the engine's own matchMedia — which is where
                     // the MediaQueryList identity lives.
                     mql: t(matchMedia('(min-width:1px), (max-width:2px)')),
                     perf: t(performance),
                     doc: t(document), scr: t(screen), loc: t(location), hist: t(history),
                     navInst: navigator instanceof Navigator,
                     winInst: window instanceof Window,
                     winEvt: window instanceof EventTarget,
                     winTag: Object.prototype.toString.call(window),
                     chain: chain };
        })()"#;
        let v = boot_and_eval(&blank_url(), expr).await;
        for (key, want_ctor, want_tag) in [
            ("nav", "Navigator", "[object Navigator]"),
            ("vv", "VisualViewport", "[object VisualViewport]"),
            ("mql", "MediaQueryList", "[object MediaQueryList]"),
            ("perf", "Performance", "[object Performance]"),
            ("scr", "Screen", "[object Screen]"),
            ("loc", "Location", "[object Location]"),
            ("hist", "History", "[object History]"),
        ] {
            assert_eq!(
                v[key],
                serde_json::json!([want_ctor, want_tag]),
                "{key} identity: {v}"
            );
        }
        assert_eq!(v["doc"], serde_json::json!(["HTMLDocument", "[object HTMLDocument]"]));
        assert_eq!(v["navInst"], serde_json::json!(true), "{v}");
        assert_eq!(v["winInst"], serde_json::json!(true), "{v}");
        assert_eq!(v["winEvt"], serde_json::json!(true), "{v}");
        assert_eq!(v["winTag"], serde_json::json!("[object Window]"), "{v}");
        assert_eq!(
            v["chain"],
            serde_json::json!(["Window", "EventTarget", "EventTarget", "Object"]),
            "Chrome's window prototype chain: {v}"
        );
    });
}

// ---------------------------------------------------------------------------
// 4. Audio / RTC shells
// ---------------------------------------------------------------------------

#[test]
fn w759a_audio_and_rtc_shells_are_real_surfaces() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let expr = r#"(() => {
            const out = {};
            try {
                const ac = new AudioContext();
                out.sr = ac.sampleRate;
                out.state = ac.state;
                out.dest = ac.destination && ac.destination.constructor && ac.destination.constructor.name;
                const osc = ac.createOscillator();
                const gain = ac.createGain();
                gain.gain.value = 0.5;
                out.gain = gain.gain.value;
                osc.frequency.value = 440;
                out.freq = osc.frequency.value;
                osc.connect(gain);
                gain.connect(ac.destination);
                osc.start(0); osc.stop(0.01);
                out.osc = (osc.constructor && osc.constructor.name) + ':' + typeof osc.start;
                out.analyser = typeof ac.createAnalyser();
                out.buffer = (() => { const b = ac.createBuffer(1, 8, 44100);
                    return [b.numberOfChannels, b.length, b.sampleRate]; })();
                out.acInst = ac instanceof AudioContext;
                ac.close();
                out.closed = ac.state;
            } catch (e) { out.acErr = String(e && e.message); }
            try {
                const pc = new RTCPeerConnection({ iceServers: [] });
                out.cs = pc.connectionState;
                out.ss = pc.signalingState;
                out.dc = typeof pc.createDataChannel;
                const ch = pc.createDataChannel('x');
                out.ch = [ch.label, ch.readyState, typeof ch.send];
                pc.createOffer().then(o => { window.__w759offer = o && o.type + ':' + (o.sdp || '').slice(0, 2); });
                pc.close();
                out.closedState = pc.connectionState;
            } catch (e) { out.rtcErr = String(e && e.message); }
            return out;
        })()"#;
        let v = boot_and_eval(&blank_url(), expr).await;
        assert!(v.get("acErr").is_none(), "AudioContext threw: {v}");
        assert_eq!(v["sr"], serde_json::json!(44100), "{v}");
        assert_eq!(v["state"], serde_json::json!("suspended"), "{v}");
        assert_eq!(v["dest"], serde_json::json!("AudioDestinationNode"), "{v}");
        assert_eq!(v["gain"], serde_json::json!(0.5), "{v}");
        assert_eq!(v["freq"], serde_json::json!(440), "{v}");
        assert_eq!(v["osc"], serde_json::json!("OscillatorNode:function"), "{v}");
        assert_eq!(v["analyser"], serde_json::json!("object"), "{v}");
        assert_eq!(v["buffer"], serde_json::json!([1, 8, 44100]), "{v}");
        assert_eq!(v["acInst"], serde_json::json!(true), "{v}");
        assert_eq!(v["closed"], serde_json::json!("closed"), "{v}");
        assert!(v.get("rtcErr").is_none(), "RTCPeerConnection threw: {v}");
        assert_eq!(v["cs"], serde_json::json!("new"), "{v}");
        assert_eq!(v["ss"], serde_json::json!("stable"), "{v}");
        assert_eq!(v["dc"], serde_json::json!("function"), "{v}");
        assert_eq!(v["ch"], serde_json::json!(["x", "connecting", "function"]), "{v}");
        assert_eq!(v["closedState"], serde_json::json!("closed"), "{v}");
    });
}

// ---------------------------------------------------------------------------
// 5. Notification / geolocation
// ---------------------------------------------------------------------------

#[test]
fn w759a_notification_and_geolocation_are_present() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let expr = r#"(() => {
            const out = {
                perm: typeof Notification !== 'undefined' ? Notification.permission : 'NO_CTOR',
                max: typeof Notification !== 'undefined' ? Notification.maxActions : 'NO_CTOR',
                reqPerm: typeof Notification !== 'undefined' ? typeof Notification.requestPermission : 'NO_CTOR',
                geo: typeof navigator.geolocation,
                geoFn: typeof (navigator.geolocation && navigator.geolocation.getCurrentPosition),
                geoWatch: typeof (navigator.geolocation && navigator.geolocation.watchPosition),
                geoTag: navigator.geolocation ? Object.prototype.toString.call(navigator.geolocation) : 'NONE',
            };
            return out;
        })()"#;
        let v = boot_and_eval(&blank_url(), expr).await;
        assert_eq!(v["perm"], serde_json::json!("default"), "{v}");
        assert_eq!(v["max"], serde_json::json!(2), "{v}");
        assert_eq!(v["reqPerm"], serde_json::json!("function"), "{v}");
        assert_eq!(v["geo"], serde_json::json!("object"), "{v}");
        assert_eq!(v["geoFn"], serde_json::json!("function"), "{v}");
        assert_eq!(v["geoWatch"], serde_json::json!("function"), "{v}");
        assert_eq!(v["geoTag"], serde_json::json!("[object Geolocation]"), "{v}");
    });
}

// ---------------------------------------------------------------------------
// 6. navigator primitives
// ---------------------------------------------------------------------------

#[test]
fn w759a_navigator_primitives_are_spec_shaped() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let expr = r#"(() => {
            const out = {};
            for (const k of ['usb','serial','hid','gpu','locks','wakeLock','presentation']) {
                const o = navigator[k];
                out[k] = o ? Object.prototype.toString.call(o) : 'undefined';
            }
            out.usbReq = typeof navigator.usb.requestDevice;
            out.serialReq = typeof navigator.serial.requestPort;
            out.hidReq = typeof navigator.hid.requestDevice;
            out.gpuReq = typeof navigator.gpu.requestAdapter;
            out.locksReq = typeof navigator.locks.request;
            out.wlReq = typeof navigator.wakeLock.request;
            out.presReq = typeof (navigator.presentation.defaultRequest && navigator.presentation.defaultRequest.start);
            // The cdp prelude hoists every navigator member onto
            // Navigator.prototype (Chrome's shape). The fp prelude re-stamps
            // ~20 persona values as own props afterwards, so the final
            // `Object.keys(navigator)` is not empty — pin the hoist itself.
            out.protoHasUA = Object.prototype.hasOwnProperty.call(Navigator.prototype, 'userAgent');
            out.protoHasPlatform = Object.prototype.hasOwnProperty.call(Navigator.prototype, 'platform');
            return out;
        })()"#;
        let v = boot_and_eval(&blank_url(), expr).await;
        for (k, tag) in [
            ("usb", "[object USB]"),
            ("serial", "[object Serial]"),
            ("hid", "[object HID]"),
            ("gpu", "[object GPU]"),
            ("locks", "[object LockManager]"),
            ("wakeLock", "[object WakeLock]"),
            ("presentation", "[object Presentation]"),
        ] {
            assert_eq!(v[k], serde_json::json!(tag), "{k}: {v}");
        }
        assert_eq!(v["usbReq"], serde_json::json!("function"), "{v}");
        assert_eq!(v["serialReq"], serde_json::json!("function"), "{v}");
        assert_eq!(v["hidReq"], serde_json::json!("function"), "{v}");
        assert_eq!(v["gpuReq"], serde_json::json!("function"), "{v}");
        assert_eq!(v["locksReq"], serde_json::json!("function"), "{v}");
        assert_eq!(v["wlReq"], serde_json::json!("function"), "{v}");
        assert_eq!(v["presReq"], serde_json::json!("function"), "{v}");
        assert_eq!(v["protoHasUA"], serde_json::json!(true), "{v}");
        assert_eq!(v["protoHasPlatform"], serde_json::json!(true), "{v}");
    });
}

// ---------------------------------------------------------------------------
// 7. UA computed style: the prelude table must equal crates/css/src/ua.rs
// ---------------------------------------------------------------------------

/// The fixture both sides are compared on. Every element the Rust UA table
/// knows about appears exactly once, nested the way the parser keeps it.
const UA_FIXTURE: &str = "<!doctype html><html id='t-html'><head></head><body id='t-body'>\
<h1 id='t-h1'>a</h1><h2 id='t-h2'>a</h2><h3 id='t-h3'>a</h3><h4 id='t-h4'>a</h4>\
<h5 id='t-h5'>a</h5><h6 id='t-h6'>a</h6><p id='t-p'>a</p>\
<ul id='t-ul'><li id='t-li'>a</li></ul><ol id='t-ol'><li>a</li></ol>\
<dl id='t-dl'><dt>a</dt><dd id='t-dd'>a</dd></dl>\
<blockquote id='t-blockquote'>a</blockquote><figure id='t-figure'>a</figure>\
<pre id='t-pre'>a</pre><code id='t-code'>a</code><b id='t-b'>a</b><i id='t-i'>a</i>\
<u id='t-u'>a</u><s id='t-s'>a</s><small id='t-small'>a</small><big id='t-big'>a</big>\
<sub id='t-sub'>a</sub><sup id='t-sup'>a</sup><mark id='t-mark'>a</mark><hr id='t-hr'>\
<table id='t-table'><caption id='t-caption'>a</caption>\
<thead id='t-thead'><tr id='t-tr'><th id='t-th'>a</th></tr></thead>\
<tbody><tr><td id='t-td'>a</td></tr></tbody></table>\
<fieldset id='t-fieldset'><legend id='t-legend'>a</legend></fieldset>\
<input id='t-input'><input id='t-input-checkbox' type='checkbox'>\
<input id='t-input-radio' type='radio'><input id='t-input-file' type='file'>\
<input id='t-input-button' type='button'><button id='t-button'>a</button>\
<select id='t-select'><option id='t-option'>a</option></select>\
<textarea id='t-textarea'>a</textarea><progress id='t-progress'></progress>\
<dialog id='t-dialog'>a</dialog><a id='t-a' href='#x'>a</a>\
<center id='t-center'>a</center><details><summary id='t-summary'>a</summary></details>\
<abbr id='t-abbr' title='t'>a</abbr><div id='t-div'>a</div><span id='t-span'>a</span>\
<table id='t-table-border' border='1' cellpadding='4'><tr><td id='t-td-border'>a</td></tr></table>\
</body></html>";

fn ua_ids() -> Vec<&'static str> {
    UA_FIXTURE
        .match_indices("id='")
        .map(|(i, m)| {
            let rest = &UA_FIXTURE[i + m.len()..];
            &rest[..rest.find('\'').unwrap()]
        })
        .filter(|id| id.starts_with("t-"))
        .collect()
}

#[test]
fn w759a_prelude_ua_layer_equals_crates_css_ua() {
    // Rust side: the authoritative UA layer.
    let doc = dom::parse_html(UA_FIXTURE);
    let styles = css::compute_document_styles(&doc, &[]);
    let ids = ua_ids();

    let mut expected: std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>> =
        std::collections::BTreeMap::new();
    for id in &ids {
        let sel = format!("#{id}");
        let Ok(nodes) = doc.query_selector_all(&sel) else { continue };
        let Some(node_id) = nodes.first().copied() else { continue };
        let Some(style) = styles.get(node_id.as_u32() as usize) else { continue };
        let mut map = std::collections::BTreeMap::new();
        // UA-origin properties: present in iter(), absent from the
        // declared-only view.
        for (name, value) in style.iter() {
            if style.get(name).is_none() {
                map.insert(name.to_string(), value.to_string());
            }
        }
        // `display` is the one UA property the declared view keeps.
        if let Some(d) = style.get("display") {
            map.insert("display".to_string(), d.to_string());
        }
        // `font-family` is excluded: the prelude unquotes a multi-word family
        // in the computed view (a pre-existing WPT-driven serialization rule
        // that also applies to the initial value), so its text differs from
        // the UA table's quoted form on BOTH lanes. Tracked separately.
        map.remove("font-family");
        if !map.is_empty() {
            expected.insert(id.to_string(), map);
        }
    }
    assert!(
        expected.len() >= 30,
        "the Rust UA layer produced only {} elements — fixture drift",
        expected.len()
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let url = format!("data:text/html,{}", pct(UA_FIXTURE));
        let expr = r#"(() => {
            const out = {};
            for (const el of document.querySelectorAll('[id^="t-"]')) {
                const cs = getComputedStyle(el);
                const m = {};
                for (const k of Object.keys(cs)) {
                    // KYVELIX-W762A: collect EVERY key, not just dashed ones.
                    // The Rust side's `expected` drives the comparison, so
                    // camelCase aliases (marginTop) are simply never looked up
                    // and are harmless — but the non-dashed UA longhands
                    // (`color`, `cursor`, `display`) MUST be collected or they
                    // compare as "" against the Rust layer. The old
                    // `indexOf('-') < 0` skip dropped them, which the W759A
                    // floor assertion (150) masked on its run and which this
                    // wave exposed once the floor was lowered to 60.
                    m[k] = cs[k];
                }
                out[el.id] = m;
            }
            return out;
        })()"#;
        let got = boot_and_eval(&url, expr).await;
        let mut checked = 0usize;
        // The default lane builds its tree with the PRELUDE's parser, so an
        // exotic element the two parsers place differently is tolerated (it
        // is simply not compared) — a silent pass is not: the count below
        // fails the test if more than a couple go missing.
        let mut missing: Vec<&str> = Vec::new();
        for (id, props) in &expected {
            let Some(obj) = got.get(id) else {
                missing.push(id.as_str());
                continue;
            };
            for (prop, want) in props {
                let have = obj.get(prop).and_then(|v| v.as_str()).unwrap_or("");
                assert_eq!(
                    have, want,
                    "#{id} {{ {prop} }}: prelude {have:?} != crates/css/src/ua.rs {want:?} \
                     — the JS UA table drifted from the Rust one"
                );
                checked += 1;
            }
        }
        assert!(
            missing.len() <= 3,
            "{} fixture elements missing from the prelude DOM: {missing:?}",
            missing.len()
        );
        // Floor, not a target: the exact count depends on how many UA
        // properties the Rust layer reports for this fixture (the comparison
        // above already covers EVERY one of them, and `expected.len() >= 30`
        // rules out a vacuous pass). Keep the message carrying the counts so
        // the next run reports the real numbers.
        assert!(
            checked >= 60,
            "only {checked} UA properties compared ({} elements, {} missing)",
            expected.len(),
            missing.len()
        );
    });
}

// ---------------------------------------------------------------------------
// 8. Worker pump: both directions
// ---------------------------------------------------------------------------

#[test]
fn w759a_worker_messaging_round_trips_both_ways() {
    // A worker that (a) posts once on load (worker -> owner) and (b) echoes
    // every message it receives (owner -> worker -> owner).
    let worker_js = "self.onmessage = function (e) { self.postMessage({ echo: e.data }); };\
self.postMessage({ ready: 1 });";
    let worker_url = format!("data:text/javascript,{}", pct(worker_js));

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let ws_url = start_server().await;
        let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
        let session = nav_to(&mut ws, &blank_url()).await;

        let setup = format!(
            r#"(() => {{
                window.__w759 = {{ got: [], worker: null, err: null }};
                try {{
                    const w = new Worker({worker_url:?});
                    window.__w759.worker = w;
                    w.onmessage = function (e) {{ window.__w759.got.push(e.data); }};
                    w.onerror = function (e) {{ window.__w759.err = String(e && e.message); }};
                    w.postMessage({{ ping: 7 }});
                }} catch (e) {{ window.__w759.err = String(e && e.message); }}
                return 1;
            }})()"#
        );
        let _ = eval_value(&mut ws, &session, 10, &setup).await;

        // The pump runs after every evaluate, so the two setTimeout(0) hops
        // (worker->owner ready post, owner->worker ping, echo back) have all
        // landed by the second evaluate.
        let mut got = serde_json::json!([]);
        for i in 0..20 {
            got = eval_value(
                &mut ws,
                &session,
                11 + i,
                "JSON.stringify(window.__w759.got)",
            )
            .await;
            let parsed: Vec<serde_json::Value> =
                serde_json::from_str(got.as_str().unwrap_or("[]")).unwrap_or_default();
            if parsed.len() >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let err = eval_value(&mut ws, &session, 40, "String(window.__w759.err)").await;
        let list: Vec<serde_json::Value> =
            serde_json::from_str(got.as_str().unwrap_or("[]")).unwrap_or_default();
        assert_eq!(err, serde_json::json!("null"), "worker error: {err}");
        assert!(
            list.iter().any(|v| v.get("ready") == Some(&serde_json::json!(1))),
            "worker -> owner message missing: {list:?}"
        );
        assert!(
            list.iter()
                .any(|v| v.get("echo") == Some(&serde_json::json!({ "ping": 7 }))),
            "owner -> worker -> owner round-trip missing: {list:?}"
        );
    });
}

// ---------------------------------------------------------------------------
// 9. determinism: the surface is identical in two worlds of one persona
// ---------------------------------------------------------------------------

#[test]
fn w759a_surface_is_identical_across_worlds() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let expr = r#"(() => JSON.stringify({
            chain: (() => { const c = []; let p = Object.getPrototypeOf(window);
                for (let i = 0; i < 4 && p; i++) { c.push(p.constructor && p.constructor.name); p = Object.getPrototypeOf(p); }
                return c; })(),
            nav: navigator.constructor.name,
            navProto: Object.prototype.hasOwnProperty.call(Navigator.prototype, 'userAgent'),
            all: String(typeof document.all),
            sr: new AudioContext().sampleRate,
            perm: Notification.permission,
            prims: ['usb','serial','hid','gpu','locks','wakeLock','presentation']
                .map(k => Object.prototype.toString.call(navigator[k])).join(','),
            body: getComputedStyle(document.body).marginTop,
            h1: getComputedStyle(document.querySelector('h1')).fontSize,
            globals: Object.getOwnPropertyNames(window).filter(n => n.indexOf('__ky') === 0).length,
        }))()"#;
        let first = boot_and_eval(&blank_url(), expr).await;
        let second = boot_and_eval(&blank_url(), expr).await;
        assert_eq!(first, second, "surface differs between worlds");
        let parsed: serde_json::Value =
            serde_json::from_str(first.as_str().unwrap_or("{}")).unwrap();
        assert_eq!(parsed["globals"], serde_json::json!(0));
        assert_eq!(parsed["body"], serde_json::json!("8px"));
        assert_eq!(parsed["h1"], serde_json::json!("32px"));
    });
}
