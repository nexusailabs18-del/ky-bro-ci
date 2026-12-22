//! KYVELIX-VIRTUAL-VIEWPORT probe (Agent B) — the acceptance gate for the
//! Deterministic Virtual Viewport + Hydration Stubs (env flag
//! `KYVELIX_VIRTUAL_VIEWPORT=1`, plumbed exactly like `KYVELIX_REAL_REALMS`:
//! read once per `Dispatcher::new`, exported to spawned engines via the
//! process environment). ONE flag enables BOTH features:
//!
//!   (1) Virtual viewport MODE: `getBoundingClientRect`/`getClientRects`
//!       return a fixed PER-TAG rect (deterministic — no style/layout
//!       dependence), and `IntersectionObserver.observe()` schedules a
//!       microtask callback whose entry always reports
//!       `isIntersecting: true` / `intersectionRatio: 1` with the fake
//!       geometry — so React-style lazy-loaders fire IMMEDIATELY.
//!   (2) Hydration stubs: `Math.random()` becomes a persona-seeded
//!       deterministic PRNG (mulberry32; the seed is derived Rust-side via
//!       the fp crate's Xorshift64Star) and `Date.now()`/`new Date()` freeze
//!       to a persona-derived timestamp — identical across engine boots.
//!
//! Like `realm_diff.rs`, this is its own test binary, so setting the env
//! flag in-process cannot leak into the other cdp test binaries. Each test
//! sets/clears the flag before booting its server (the Dispatcher reads it
//! once in `CdpServer::new`), and tests run with `--test-threads=1`.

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

/// Send a CDP command (optionally session-scoped) and read until the
/// response with the matching id.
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

/// Boot a fresh server with the flag set per `flag`, load `data_url`, and
/// return the value of `expr`. The env flag is read once per
/// `CdpServer::new` → `Dispatcher::new`, so it must be set/cleared BEFORE
/// `start_server`. Command ids 1-5 are used by attach+navigate; the probe
/// eval uses id 6.
async fn boot_and_eval(flag: bool, data_url: &str, expr: &str) -> serde_json::Value {
    if flag {
        std::env::set_var("KYVELIX_VIRTUAL_VIEWPORT", "1");
    } else {
        std::env::remove_var("KYVELIX_VIRTUAL_VIEWPORT");
    }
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
    let nav = call(&mut ws, 5, "Page.navigate", serde_json::json!({ "url": data_url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "Page.navigate error: {nav}");
    eval_value(&mut ws, &session, 6, expr).await
}

/// (a) Flag ON: an IntersectionObserver-based lazy loader (the React
/// react-lazy / IO-loader pattern — a div that flips a flag in the IO
/// callback) must fire IMMEDIATELY, with the full deterministic entry shape.
#[tokio::test]
async fn flag_on_io_lazy_loader_fires_immediately() {
    std::env::set_var("KYVELIX_VIRTUAL_VIEWPORT", "1");
    let page_html = r#"<html><body><div id="lazy"></div><script>
        window.__loaded = false;
        window.__entryOk = false;
        window.__obsOk = false;
        var el = document.getElementById('lazy');
        var io = new IntersectionObserver(function(entries, obs) {
            var e = entries[0];
            window.__loaded = (e.isIntersecting === true);
            window.__entryOk = (e.intersectionRatio === 1)
                && (e.target === el)
                && (e.boundingClientRect.width === 1200 && e.boundingClientRect.height === 100)
                && (e.rootBounds.width === 1280 && e.rootBounds.height === 720)
                && (e.intersectionRect.width === 1200 && e.intersectionRect.height === 100);
            window.__obsOk = (obs === io);
        }, { root: null, rootMargin: '0px', threshold: 0 });
        io.observe(el);
    </script></body></html>"#;
    let data_url = format!("data:text/html,{}", pct(page_html));
    // The IO callback is a microtask: Runtime.evaluate drains jobs, so by
    // the time this eval returns the callback has fired.
    let v = boot_and_eval(true, &data_url, "JSON.stringify([window.__loaded, window.__entryOk, window.__obsOk])").await;
    assert_eq!(
        v,
        serde_json::json!("[true,true,true]"),
        "VIRTUAL VIEWPORT: the IO lazy loader must fire immediately with isIntersecting:true, ratio 1, fake geometry and observer identity"
    );

    // unobserve/disconnect/takeRecords behave: a fresh observer's
    // takeRecords() is empty before observe, and after disconnect the
    // pending notification is dropped.
    let probe = r#"
        var out = {};
        var io2 = new IntersectionObserver(function(entries) { out.fired = true; }, {});
        out.takeEmpty = (io2.takeRecords().length === 0);
        var el2 = document.createElement('div');
        document.body.appendChild(el2);
        io2.observe(el2);
        io2.disconnect();
        out.takeAfterDisconnect = (io2.takeRecords().length === 0);
        JSON.stringify(out)
    "#;
    let v = boot_and_eval(true, &format!("data:text/html,{}", pct("<html><body></body></html>")), probe).await;
    assert_eq!(
        v,
        serde_json::json!(r#"{"takeEmpty":true,"takeAfterDisconnect":true}"#),
        "VIRTUAL VIEWPORT: IO takeRecords/disconnect must behave"
    );
    std::env::remove_var("KYVELIX_VIRTUAL_VIEWPORT");
}

/// (b) Flag ON: getBoundingClientRect returns the SAME rect for the same
/// tag on two consecutive calls (and for two distinct elements of the same
/// tag) — the fixed per-tag table, independent of style/layout.
#[tokio::test]
async fn flag_on_geometry_is_per_tag_deterministic() {
    std::env::set_var("KYVELIX_VIRTUAL_VIEWPORT", "1");
    let probe = r#"
        var img1 = document.createElement('img');
        img1.style.width = '3px'; img1.style.position = 'absolute'; img1.style.left = '999px';
        var r1 = img1.getBoundingClientRect();
        var r2 = img1.getBoundingClientRect();
        var img2 = document.createElement('img');
        var r3 = img2.getBoundingClientRect();
        function rect(tag) {
            var r = document.createElement(tag).getBoundingClientRect();
            return [r.left, r.top, r.right, r.bottom, r.width, r.height];
        }
        JSON.stringify({
            sameCall: (r1.left === r2.left && r1.top === r2.top && r1.width === r2.width && r1.height === r2.height),
            sameTag: (r1.left === r3.left && r1.top === r3.top && r1.width === r3.width && r1.height === r3.height),
            styleIgnored: (r1.left === 240 && r1.top === 60 && r1.width === 800 && r1.height === 600),
            img: rect('img'), video: rect('video'), iframe: rect('iframe'),
            div: rect('div'), p: rect('p'), a: rect('a'), span: rect('span'),
            li: rect('li'), input: rect('input'),
            html: (function() { var r = document.documentElement.getBoundingClientRect(); return [r.left, r.top, r.width, r.height]; })(),
            body: (function() { var r = document.body.getBoundingClientRect(); return [r.left, r.top, r.width, r.height]; })(),
            clientRects: document.createElement('img').getClientRects().length,
            rectsMatch: (function() { var a = document.createElement('img').getClientRects()[0]; var b = document.createElement('img').getBoundingClientRect(); return a.width === b.width && a.height === b.height; })(),
            inViewport: (function() { var r = document.createElement('img').getBoundingClientRect(); return r.left < 1280 && r.top < 720 && r.right > 0 && r.bottom > 0; })()
        })
    "#;
    let data_url = format!("data:text/html,{}", pct("<html><body></body></html>"));
    let v = boot_and_eval(true, &data_url, probe).await;
    let obj: serde_json::Value = serde_json::from_str(v.as_str().expect("string value")).expect("valid json");
    assert_eq!(obj["sameCall"], serde_json::json!(true), "two consecutive calls must agree: {v}");
    assert_eq!(obj["sameTag"], serde_json::json!(true), "two elements of the same tag must agree: {v}");
    assert_eq!(obj["styleIgnored"], serde_json::json!(true), "inline style must NOT influence the virtual rect: {v}");
    assert_eq!(obj["img"], serde_json::json!([240, 60, 1040, 660, 800, 600]), "img per-tag rect: {v}");
    assert_eq!(obj["video"], serde_json::json!([240, 60, 1040, 660, 800, 600]), "video per-tag rect: {v}");
    assert_eq!(obj["iframe"], serde_json::json!([240, 60, 1040, 660, 800, 600]), "iframe per-tag rect: {v}");
    assert_eq!(obj["div"], serde_json::json!([40, 80, 1240, 180, 1200, 100]), "div per-tag rect: {v}");
    assert_eq!(obj["p"], serde_json::json!([40, 80, 1240, 180, 1200, 100]), "p per-tag rect: {v}");
    assert_eq!(obj["a"], serde_json::json!([40, 40, 280, 60, 240, 20]), "a per-tag rect: {v}");
    assert_eq!(obj["span"], serde_json::json!([40, 40, 280, 60, 240, 20]), "span per-tag rect: {v}");
    assert_eq!(obj["li"], serde_json::json!([80, 120, 1200, 160, 1120, 40]), "li indented rect: {v}");
    assert_eq!(obj["input"], serde_json::json!([40, 120, 280, 160, 240, 40]), "input control rect: {v}");
    assert_eq!(obj["html"], serde_json::json!([0, 0, 1280, 720]), "html root rect: {v}");
    assert_eq!(obj["body"], serde_json::json!([8, 8, 1264, 704]), "body rect: {v}");
    assert_eq!(obj["clientRects"], serde_json::json!(1), "getClientRects returns one fake rect: {v}");
    assert_eq!(obj["rectsMatch"], serde_json::json!(true), "getClientRects must match getBoundingClientRect: {v}");
    assert_eq!(obj["inViewport"], serde_json::json!(true), "every virtual rect must intersect the 1280x720 viewport: {v}");
    std::env::remove_var("KYVELIX_VIRTUAL_VIEWPORT");
}

/// (c) Flag ON: Math.random() returns the IDENTICAL sequence across two
/// engine boots (persona-seeded), and Date.now()/new Date() freeze to the
/// same persona-derived timestamp.
#[tokio::test]
async fn flag_on_math_random_and_date_are_boot_deterministic() {
    std::env::set_var("KYVELIX_VIRTUAL_VIEWPORT", "1");
    let probe = r#"
        JSON.stringify({
            r: [Math.random(), Math.random(), Math.random(), Math.random(), Math.random(), Math.random(), Math.random(), Math.random()],
            now: Date.now(),
            d: new Date().getTime(),
            nowIsInt: (Date.now() === Math.floor(Date.now())),
            dateCtor: (new Date() instanceof Date),
            parseStillWorks: (Date.parse('1970-01-01T00:00:00Z') === 0)
        })
    "#;
    let data_url = format!("data:text/html,{}", pct("<html><body></body></html>"));
    let boot_a = boot_and_eval(true, &data_url, probe).await;
    let boot_b = boot_and_eval(true, &data_url, probe).await;
    assert_eq!(boot_a, boot_b, "VIRTUAL VIEWPORT: Math.random sequence + frozen clock must be IDENTICAL across two engine boots");
    let a: serde_json::Value = serde_json::from_str(boot_a.as_str().expect("string value")).expect("valid json");
    let seq = a["r"].as_array().expect("r array");
    assert_eq!(seq.len(), 8);
    assert!(
        seq.iter().any(|x| x != &seq[0]),
        "the deterministic PRNG must actually advance (not a constant): {boot_a}"
    );
    for x in seq {
        let x = x.as_f64().expect("f64");
        assert!((0.0..1.0).contains(&x), "Math.random() must stay in [0,1): {boot_a}");
    }
    assert_eq!(a["now"], a["d"], "new Date() must follow the same frozen clock as Date.now(): {boot_a}");
    assert_eq!(a["nowIsInt"], serde_json::json!(true), "frozen Date.now() must be an integer ms value: {boot_a}");
    assert_eq!(a["dateCtor"], serde_json::json!(true), "new Date() must still be instanceof Date: {boot_a}");
    assert_eq!(a["parseStillWorks"], serde_json::json!(true), "Date.parse must keep working through the wrapper: {boot_a}");
    // The frozen clock is persona-derived but must be a plausible epoch-ms
    // timestamp inside the documented anchor window (see dispatch.rs
    // VV_CLOCK_ANCHOR_MS: within the 365 days before 2026-10-20).
    let now = a["now"].as_f64().expect("f64") as i64;
    assert!(
        now > 1_400_000_000_000 && now <= 1_793_000_000_000,
        "frozen clock must be a plausible recent epoch-ms timestamp: {now}"
    );
    std::env::remove_var("KYVELIX_VIRTUAL_VIEWPORT");
}

/// (d) Flag OFF: behavior is UNCHANGED — the real geometry path (legacy
/// synthetic rect for a detached element), the synchronous legacy IO, the
/// live (non-frozen, non-seeded) Math.random/Date.now, and NO virtual
/// viewport globals installed at all.
#[tokio::test]
async fn flag_off_behavior_is_unchanged() {
    std::env::remove_var("KYVELIX_VIRTUAL_VIEWPORT");
    let probe = r#"
        var out = {};
        out.noFlagGlobal = (typeof globalThis.__kyVirtualViewport === 'undefined') && !(globalThis[Symbol.for('kyvelix.internal')] && '__kyVirtualViewport' in globalThis[Symbol.for('kyvelix.internal')]);
        out.noRectHelper = (typeof globalThis.__kyVirtualRectOf === 'undefined') && !(globalThis[Symbol.for('kyvelix.internal')] && '__kyVirtualRectOf' in globalThis[Symbol.for('kyvelix.internal')]);
        out.noStubGlobal = (typeof globalThis.__kyVvRealDate === 'undefined') && !(globalThis[Symbol.for('kyvelix.internal')] && '__kyVvRealDate' in globalThis[Symbol.for('kyvelix.internal')]);
        var img = document.createElement('img');
        var r = img.getBoundingClientRect();
        out.legacyRect = (r.left === 0 && r.top === 0 && r.width === 100 && r.height === 100);
        var fired = 'no';
        var io = new IntersectionObserver(function() { fired = 'yes'; }, {});
        io.observe(img);
        out.ioSync = (fired === 'yes');
        out.randomA = Math.random();
        out.randomB = Math.random();
        out.now1 = Date.now();
        out.dateCtor = (new Date() instanceof Date);
        JSON.stringify(out)
    "#;
    let data_url = format!("data:text/html,{}", pct("<html><body></body></html>"));
    let v1 = boot_and_eval(false, &data_url, probe).await;
    let o1: serde_json::Value = serde_json::from_str(v1.as_str().expect("string value")).expect("valid json");
    assert_eq!(o1["noFlagGlobal"], serde_json::json!(true), "flag OFF must install NO __kyVirtualViewport global: {v1}");
    assert_eq!(o1["noRectHelper"], serde_json::json!(true), "flag OFF must install NO __kyVirtualRectOf helper: {v1}");
    assert_eq!(o1["noStubGlobal"], serde_json::json!(true), "flag OFF must install NO hydration-stub global: {v1}");
    assert_eq!(o1["legacyRect"], serde_json::json!(true), "flag OFF must keep the REAL geometry path (legacy 100x100 synthetic rect for a detached img): {v1}");
    assert_eq!(o1["ioSync"], serde_json::json!(true), "flag OFF must keep the synchronous legacy IntersectionObserver: {v1}");
    assert_eq!(o1["dateCtor"], serde_json::json!(true), "flag OFF new Date() instanceof Date: {v1}");
    assert_ne!(o1["randomA"], o1["randomB"], "flag OFF Math.random must be a live PRNG: {v1}");

    // Second flag-OFF boot: Math.random differs across boots (QuickJS
    // time-seeds its PRNG per context — quickjs.c js_random_init) and the
    // clock is live (advances between evals), unlike the frozen stub.
    let probe2 = r#"
        var out = {};
        out.randomA = Math.random();
        out.now1 = Date.now();
        JSON.stringify(out)
    "#;
    let v2 = boot_and_eval(false, &data_url, probe2).await;
    let o2: serde_json::Value = serde_json::from_str(v2.as_str().expect("string value")).expect("valid json");
    assert_ne!(
        o1["randomA"], o2["randomA"],
        "flag OFF Math.random must differ across engine boots (live time-seeded PRNG)"
    );
    // The live clock advances: two Date.now() draws 50ms apart must move.
    let live = r#"
        var t1 = Date.now();
        var r1 = Math.random();
        JSON.stringify({ t1: t1, r1: r1 })
    "#;
    let v3 = boot_and_eval(false, &data_url, live).await;
    let o3: serde_json::Value = serde_json::from_str(v3.as_str().expect("string value")).expect("valid json");
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    let v4 = boot_and_eval(false, &data_url, r#"JSON.stringify({ t2: Date.now(), r2: Math.random() })"#).await;
    let o4: serde_json::Value = serde_json::from_str(v4.as_str().expect("string value")).expect("valid json");
    assert!(
        o4["t2"].as_f64().expect("f64") > o3["t1"].as_f64().expect("f64"),
        "flag OFF Date.now() must be the LIVE clock (advances across boots), not frozen"
    );
    assert_ne!(o3["r1"], o4["r2"], "flag OFF Math.random must differ across boots");
}
