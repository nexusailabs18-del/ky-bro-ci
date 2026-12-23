//! KYVELIX-W668A — extraction-mode geometry regression: "write the DOM, then
//! read geometry 100×" must cost O(1) per read in the LEGACY JS-shim path.
//!
//! WHY THIS TEST EXISTS
//! --------------------
//! W664A/W666A found the Amazon wedge: in extraction mode on the legacy
//! JS-shim DOM path (native DOM unsupported → shim fallback), EVERY geometry
//! probe serialized the whole live DOM to the Rust stub provider
//! (`__kyOffsetFlatten` + `JSON.stringify`, ~78 ms per read at ~1k nodes) and
//! `__kyStubLayoutTree` paid that cost PER NODE, i.e. O(n²) per
//! `elementFromPoint` — measured at **120 s for ONE hit test on a 1.7k-node
//! document** (W668A probe). A page-JS write→read loop therefore starved the
//! QuickJS lane and CDP went silent > 30 s (0/5 runs).
//!
//! The fix makes the shim answer geometry from the deterministic per-tag stub
//! (the same numbers the KYVELIX-VIRTUAL_VIEWPORT mode installs) with no
//! document serialization, memoized per element — O(1) per read.
//!
//! Thresholds are deliberately loose (CI hosts are shared): the old cost was
//! 75–201 ms PER READ, so `median < 2 ms` still separates the fixed path from
//! the regression by two orders of magnitude.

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

/// Boot a fresh server with `vars` set, load `html`, and evaluate `expr`.
async fn boot_and_eval(vars: &[(&str, Option<&str>)], html: &str, expr: &str) -> serde_json::Value {
    for (k, v) in vars {
        match v {
            Some(val) => std::env::set_var(k, val),
            None => std::env::remove_var(k),
        }
    }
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
    eval_value(&mut ws, &session, 6, expr).await
}

/// ~1,000 elements: 340 div.c rows each holding a span + an anchor, plus a
/// <style> and a <script> (the Amazon shape: content rows + inline script).
fn big_page() -> String {
    let mut rows = String::new();
    for i in 0..340 {
        rows.push_str(&format!(
            "<div class=\"c\" id=\"d{i}\"><span>item {i}</span><a href=\"#x\">l{i}</a></div>"
        ));
    }
    format!(
        "<html><head><title>w668a</title><style>.c{{margin:1px;display:block}}</style></head>\
         <body>{rows}<script>window.__ready=1</script></body></html>"
    )
}

/// The probe: (1) the write→read loop, (2) an Amazon-like row loop, (3) one
/// `elementFromPoint` on the same document, (4) hidden/offsetParent sanity.
// KYVELIX-W669A: r##" — the probe JS contains href="#a", which closed the
// r#"..."# literal early and made this file unparseable (blocked cdp CI).
const PROBE: &str = r##"
(() => {
  const I = globalThis[Symbol.for('kyvelix.internal')] || {};
  const d = document, body = d.body;
  const fl = {
    extract: I.__kyExtractMode === true,
    scrapeGeom: I.__kyScrapeGeometry === true,
    stubFast: I.__kyScrapeStubFast !== false,
    nativeDom: I.__kyNativeDomActive === true,
  };
  // (1) DOM write then gBCR, 100 iterations.
  const reads = [];
  for (let i = 0; i < 100; i++) {
    const dv = d.createElement('div');
    dv.textContent = 'x';
    body.appendChild(dv);
    const a = performance.now();
    void d.documentElement.getBoundingClientRect();
    reads.push(performance.now() - a);
  }
  reads.sort((x, y) => x - y);
  const med = reads[50], p95 = reads[95];
  const elems = d.querySelectorAll('*').length;
  // (2) Amazon-like: build a row (innerHTML), append, read 3 geometry props,
  // churn className, read again — 200 cycles.
  const t0 = performance.now();
  let junk = 0;
  for (let i = 0; i < 200; i++) {
    const row = d.createElement('div');
    row.className = 'c' + (i % 7);
    row.innerHTML = '<span>p</span><a href="#a">a</a>';
    body.appendChild(row);
    const r = row.getBoundingClientRect();
    junk += r.width + row.offsetWidth + row.scrollHeight + row.offsetTop;
    row.className = 'changed';
    junk += row.getBoundingClientRect().height;
  }
  const rowMs = performance.now() - t0;
  // (3) ONE hit test on the whole (now ~1.7k node) document.
  const t1 = performance.now();
  const hit = d.elementFromPoint(100, 100);
  const hitMs = performance.now() - t1;
  // (4) hidden elements still report a zero box; offsetParent is not null for
  // a normal element (the classic "is rendered" probe).
  const h = d.createElement('div');
  h.hidden = true;
  body.appendChild(h);
  const hr = h.getBoundingClientRect();
  const vis = d.createElement('div');
  vis.style.display = 'none';
  body.appendChild(vis);
  const vr = vis.getBoundingClientRect();
  const norm = d.getElementById('d5');
  const nr = norm.getBoundingClientRect();
  const op = norm.offsetParent ? norm.offsetParent.localName : null;
  return JSON.stringify({
    flags: fl,
    elems: elems,
    medianMs: Math.round(med * 1000) / 1000,
    p95Ms: Math.round(p95 * 1000) / 1000,
    rowCycleMs: Math.round(rowMs),
    hitMs: Math.round(hitMs),
    hitTag: hit ? hit.localName : null,
    junk: Math.round(junk),
    hiddenW: hr.width, hiddenH: hr.height,
    dispNoneW: vr.width, dispNoneH: vr.height,
    normalW: nr.width, normalH: nr.height,
    offsetParent: op,
  });
})()
"##;

fn parse(v: &serde_json::Value) -> serde_json::Value {
    let s = v.as_str().expect("probe returned a JSON string");
    serde_json::from_str(s).expect("probe JSON")
}

/// W668A (1): extraction mode, LEGACY shim path (native DOM forced off — the
/// Amazon fallback case): 100 write→read cycles must be O(1) per read, the
/// Amazon-like row loop bounded, and ONE hit test must not be O(n²).
#[tokio::test]
async fn w668a_extraction_shim_geometry_is_o1_per_read() {
    let out = boot_and_eval(
        &[
            ("KYVELIX_EXTRACTION_MODE", Some("1")),
            ("KYVELIX_SCRAPE_STUB_GEOMETRY", None),
            ("KYVELIX_SCRAPE_STUB_FAST", None),
            ("KYVELIX_NATIVE_DOM", Some("0")),
            ("KYVELIX_VIRTUAL_VIEWPORT", None),
        ],
        &big_page(),
        PROBE,
    )
    .await;
    let p = parse(&out);
    assert_eq!(p["flags"]["extract"], serde_json::json!(true), "extraction mode must be on: {p}");
    assert_eq!(p["flags"]["scrapeGeom"], serde_json::json!(true), "stub geometry must be on: {p}");
    assert_eq!(p["flags"]["stubFast"], serde_json::json!(true), "the O(1) shim stub must be on: {p}");
    assert_eq!(p["flags"]["nativeDom"], serde_json::json!(false), "the legacy shim path must be taken: {p}");
    let elems = p["elems"].as_u64().unwrap_or(0);
    assert!(elems >= 1000, "the fixture must load ~1k elements, got {elems}");

    // The regression: 75–201 ms per read before the fix.
    let med = p["medianMs"].as_f64().expect("medianMs");
    let p95 = p["p95Ms"].as_f64().expect("p95Ms");
    assert!(
        med < 2.0,
        "W668A REGRESSION: median geometry read must be < 2 ms/read in extraction mode \
         (was 75–201 ms when every read serialized the live DOM); got {med} ms (p95 {p95} ms) — {p}"
    );
    // Amazon-like row loop: 200 rows appended + 5 geometry reads each (+ the
    // offsetParent/offsetWidth paths). Was ~3 reads × 78 ms per row.
    let row_cycle = p["rowCycleMs"].as_f64().expect("rowCycleMs");
    assert!(
        row_cycle < 1500.0,
        "W668A REGRESSION: the Amazon-like 200-row write+read loop took {row_cycle} ms \
         ({:.2} ms per cycle) — expected well under 1.5 s — {p}",
        row_cycle / 200.0
    );
    // ONE elementFromPoint on ~1.7k nodes: measured 120 s before the fix.
    let hit_ms = p["hitMs"].as_f64().expect("hitMs");
    assert!(
        hit_ms < 500.0,
        "W668A REGRESSION: one elementFromPoint() on a ~1.7k-node document took {hit_ms} ms \
         (was 120,000 ms — O(n²) whole-document serialization per box) — {p}"
    );
    assert!(p["hitTag"].is_string(), "elementFromPoint must return an element: {p}");
    // Visibility + offsetParent sanity (the fast stub must not report hidden
    // content as laid out, and must not read as "not rendered").
    assert_eq!(p["hiddenW"], serde_json::json!(0), "hidden elements have a zero box: {p}");
    assert_eq!(p["hiddenH"], serde_json::json!(0), "hidden elements have a zero box: {p}");
    assert_eq!(p["dispNoneW"], serde_json::json!(0), "inline display:none → zero box: {p}");
    assert_eq!(p["dispNoneH"], serde_json::json!(0), "inline display:none → zero box: {p}");
    let nw = p["normalW"].as_f64().expect("normalW");
    assert!(nw > 0.0, "a normal element must have a non-zero stub box: {p}");
    assert!(p["offsetParent"].is_string(), "offsetParent must resolve for a normal element: {p}");
}

/// W668A (2): full_compat (extraction OFF) is untouched — the fast stub must
/// stay disabled and real layout geometry must still be answered (a styled
/// 123×45 box reads back as 123×45, not the 1200×100 stub).
#[tokio::test]
async fn w668a_full_compat_geometry_unchanged() {
    let html = r#"<html><body><div id="box" style="width:123px;height:45px;padding:0;border:0"></div></body></html>"#;
    let out = boot_and_eval(
        &[
            ("KYVELIX_EXTRACTION_MODE", None),
            ("KYVELIX_SCRAPE_STUB_GEOMETRY", None),
            ("KYVELIX_SCRAPE_STUB_FAST", None),
            ("KYVELIX_NATIVE_DOM", None),
            ("KYVELIX_VIRTUAL_VIEWPORT", None),
        ],
        html,
        r#"(() => {
            const I = globalThis[Symbol.for('kyvelix.internal')] || {};
            const r = document.getElementById('box').getBoundingClientRect();
            return JSON.stringify({
              extract: I.__kyExtractMode === true,
              scrapeGeom: I.__kyScrapeGeometry === true,
              stubFast: I.__kyScrapeStubFast === true,
              w: r.width, h: r.height,
            });
        })()"#,
    )
    .await;
    let p = parse(&out);
    assert_eq!(p["extract"], serde_json::json!(false), "full_compat must not be extraction: {p}");
    assert_eq!(p["scrapeGeom"], serde_json::json!(false), "stub geometry must be off: {p}");
    assert_eq!(p["stubFast"], serde_json::json!(false), "the fast stub must be off: {p}");
    assert_eq!(p["w"].as_f64(), Some(123.0), "full_compat keeps real layout width: {p}");
    assert_eq!(p["h"].as_f64(), Some(45.0), "full_compat keeps real layout height: {p}");
}

/// W668A (3): native-DOM mode answers geometry itself and the fast stub must
/// NOT shadow it (the guard is `__kyNativeDomActive`). This is the guard that
/// keeps the native-DOM integration verification honest — and it is exactly
/// the flag a native-DOM FALLBACK clears, after which the fast stub takes over.
#[tokio::test]
async fn w668a_native_dom_geometry_not_shadowed() {
    let html = r#"<html><body><div id="box" style="width:123px;height:45px;padding:0;border:0"></div><script>window.__x=1</script></body></html>"#;
    let out = boot_and_eval(
        &[
            ("KYVELIX_EXTRACTION_MODE", Some("1")),
            ("KYVELIX_SCRAPE_STUB_GEOMETRY", None),
            ("KYVELIX_SCRAPE_STUB_FAST", None),
            ("KYVELIX_NATIVE_DOM", None),
            ("KYVELIX_VIRTUAL_VIEWPORT", None),
        ],
        html,
        r#"(() => {
            const I = globalThis[Symbol.for('kyvelix.internal')] || {};
            const r = document.getElementById('box').getBoundingClientRect();
            const t = [];
            for (let i = 0; i < 20; i++) {
              const a = performance.now();
              void document.getElementById('box').getBoundingClientRect();
              t.push(performance.now() - a);
            }
            t.sort((x, y) => x - y);
            return JSON.stringify({
              extract: I.__kyExtractMode === true,
              nativeDom: I.__kyNativeDomActive === true,
              w: r.width, h: r.height,
              med: Math.round(t[10] * 1000) / 1000,
            });
        })()"#,
    )
    .await;
    let p = parse(&out);
    assert_eq!(p["extract"], serde_json::json!(true), "extraction mode must be on: {p}");
    assert_eq!(p["nativeDom"], serde_json::json!(true), "native DOM must answer here: {p}");
    // Native-DOM geometry is owned by the native DOM runtime (today a zero
    // box, `native_dom.rs` ELEM_PROTO stubs) — the fast shim stub must NOT
    // shadow it with its 1200x100 block table entry.
    let w = p["w"].as_f64().unwrap_or(-1.0);
    let h = p["h"].as_f64().unwrap_or(-1.0);
    assert!(
        !(w == 1200.0 && h == 100.0),
        "the fast shim stub must not shadow native-DOM geometry: {p}"
    );
    assert!(
        p["med"].as_f64().unwrap_or(999.0) < 5.0,
        "native DOM geometry reads must stay fast: {p}"
    );
}
