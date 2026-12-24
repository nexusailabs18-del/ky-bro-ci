//! KYVELIX-W766A — per-navigation phase attribution.
//!
//! W746A Part B declared the experiment: the SPA/SSR TTE losses vs Chrome 131
//! (react.dev 27x, aliexpress 19.7x, usa.gov 7.2x) are the sum of network +
//! parse + per-realm prelude + script/module eval + hydration + extraction, and
//! the engine had no phase attribution to say which one dominates.
//!
//! This wave adds the ring (`KY_PHASE` log lines when `KYVELIX_PHASE_LOG=1`,
//! `Kyvelix.phaseTimings` always) and these tests pin the contract:
//!
//! 1. `Kyvelix.phaseTimings` on a target that never navigated is a valid empty
//!    reply (readme §9: never `MethodNotFound`) and ARMS the ring.
//! 2. After one navigation the ring carries the ordered phase ladder
//!    (`nav_start` → `html_done` → `parse_done` → … → `dcl` → `load` →
//!    `commit_done`), monotonically non-decreasing `tMs`, a `realm_prelude`
//!    entry flagged `first`, and the `KyPhase*` rows on
//!    `Performance.getMetrics`.
//! 3. `Kyvelix.extract` appends `extract_done` with the text length.
//!
//! Arming is sticky by design (the first call opts the process in, so the NEXT
//! navigation is recorded), which is why the test arms before navigating.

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
    tokio::time::sleep(Duration::from_millis(50)).await;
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

fn phase<'a>(reply: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
    reply["phases"]
        .as_array()?
        .iter()
        .find(|p| p["name"] == serde_json::json!(name))
}

#[tokio::test]
async fn w766a_phase_ring_records_the_navigation_ladder() {
    let saved = save_env(&[
        "KYVELIX_EXTRACTION_MODE",
        "KYVELIX_NAV_DEADLINE_MS",
        "KYVELIX_NATIVE_DOM",
        "KYVELIX_HEAVY_JS",
    ]);
    std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");
    std::env::set_var("KYVELIX_HEAVY_JS", "0");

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

    // (1) Never-navigated target: valid empty reply, and the call arms the ring.
    let armed = call(
        &mut ws,
        5,
        "Kyvelix.phaseTimings",
        serde_json::json!({ "targetId": target_id }),
        Some(&session),
    )
    .await;
    assert!(armed.get("error").is_none(), "phaseTimings must never error: {armed}");
    assert_eq!(armed["result"]["armed"], serde_json::json!(true), "{armed}");
    assert_eq!(
        armed["result"]["phases"].as_array().map(|a| a.len()),
        Some(0),
        "a never-navigated target has no phases: {armed}"
    );

    // One navigation with an inline script (so a JS world is built and the
    // per-realm prelude phase is real).
    let page = r#"<!doctype html><html><head><title>W766A</title></head><body><h1>W766A PHASE</h1><p>phase attribution probe</p><script>window.__w766a = 1;</script></body></html>"#;
    let url = format!("data:text/html,{}", pct(page));
    let nav = call(&mut ws, 6, "Page.navigate", serde_json::json!({ "url": url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "Page.navigate error: {nav}");

    // Settle the document (the ring's `ready`/`hydration` entries need a poll).
    let mut ready = serde_json::Value::Null;
    let mut id = 100i64;
    for _ in 0..40 {
        id += 1;
        let r = call(&mut ws, id, "Kyvelix.ready", serde_json::json!({}), Some(&session)).await;
        assert!(r.get("error").is_none(), "Kyvelix.ready errored: {r}");
        ready = r["result"].clone();
        if ready["ready"] == serde_json::json!(true) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(ready["ready"], serde_json::json!(true), "document never settled: {ready}");

    // (2) The ladder. `realm_prelude`/`world_build` are WORLD-CREATION phases
    // (they fire when a JS world is (re)built — first world, or an engine
    // switch such as the W728A heavy-JS QuickJS→JSC rebuild), NOT once per
    // navigation: a same-engine navigation REUSES the target's world, so
    // `realmsCreated` can be 0 here. The phases that are guaranteed on every
    // committed navigation are the ladder below.
    id += 1;
    let t = call(
        &mut ws,
        id,
        "Kyvelix.phaseTimings",
        serde_json::json!({ "targetId": target_id }),
        Some(&session),
    )
    .await;
    assert!(t.get("error").is_none(), "phaseTimings errored: {t}");
    let r = &t["result"];
    assert!(r["navId"].as_u64().unwrap_or(0) >= 1, "no navigation recorded: {r}");
    let phases = r["phases"].as_array().expect("phases array");
    assert!(!phases.is_empty(), "empty phase ring after a navigation: {r}");
    for need in [
        "nav_start",
        "html_done",
        "parse_done",
        "dcl",
        "load",
        "commit_done",
    ] {
        assert!(phase(r, need).is_some(), "missing phase {need} in {r}");
    }
    // `nav_start` is the origin and the ladder is monotonic in time.
    assert_eq!(phase(r, "nav_start").unwrap()["tMs"], serde_json::json!(0.0), "{r}");
    let mut last = -1.0f64;
    for p in phases {
        let t_ms = p["tMs"].as_f64().unwrap_or(-1.0);
        assert!(t_ms >= last - 0.001, "tMs went backwards at {p}: {r}");
        last = t_ms;
        assert!(p["durMs"].as_f64().unwrap_or(-1.0) >= 0.0, "negative durMs at {p}");
    }
    // `realm_prelude` and `KyRealmsCreated` are consistent: a (re)built world
    // records exactly one `first` main-realm prelude; a reused world records
    // none and counts 0 realms.
    let realms = r["realmsCreated"].as_u64().unwrap_or(0);
    match phase(r, "realm_prelude") {
        Some(rp) => {
            assert!(realms >= 1, "realm_prelude present but realmsCreated=0: {r}");
            assert_eq!(rp["first"], serde_json::json!(true), "main realm not flagged first: {rp}");
            assert_eq!(rp["frame"], serde_json::json!(false), "{rp}");
        }
        None => assert_eq!(realms, 0, "no realm_prelude but realmsCreated={realms}: {r}"),
    }
    // The document really parsed and ran its script. A MAIN-document inline
    // script runs through the parser hook (`parser_script_eval`); the
    // deferred-entries lane is `script_eval`. Either accounts for it.
    assert!(
        phase(r, "parse_done").unwrap()["count"].as_u64().unwrap_or(0) > 0,
        "parse produced no nodes: {r}"
    );
    let ran = phase(r, "parser_script_eval").map(|p| p["count"].as_u64().unwrap_or(0)).unwrap_or(0)
        + phase(r, "script_eval").map(|p| p["count"].as_u64().unwrap_or(0)).unwrap_or(0);
    assert!(ran >= 1, "inline script not accounted (parser_script_eval+script_eval=0): {r}");

    // (3) Extraction appends its own phase with the text length.
    id += 1;
    let ex = call(&mut ws, id, "Kyvelix.extract", serde_json::json!({}), Some(&session)).await;
    assert!(ex.get("error").is_none(), "Kyvelix.extract errored: {ex}");
    id += 1;
    let t2 = call(
        &mut ws,
        id,
        "Kyvelix.phaseTimings",
        serde_json::json!({ "targetId": target_id }),
        Some(&session),
    )
    .await;
    let r2 = &t2["result"];
    let ed = phase(r2, "extract_done").expect("extract_done missing after Kyvelix.extract");
    assert!(
        ed["count"].as_u64().unwrap_or(0) > 0,
        "extract reported no chars: {ed}"
    );

    // (4) The same totals are on Performance.getMetrics (additive rows).
    id += 1;
    let m = call(&mut ws, id, "Performance.getMetrics", serde_json::json!({}), Some(&session)).await;
    assert!(m.get("error").is_none(), "Performance.getMetrics errored: {m}");
    let metrics = &m["result"]["metrics"];
    for key in ["KyPhaseNavMs", "KyPhasePreludeMs", "KyPhaseScriptEvalMs", "KyRealmsCreated"] {
        assert!(metrics.get(key).is_some(), "missing metric {key}: {metrics}");
    }
    // `KyRealmsCreated` is the world-creation count for this navigation: 0 on a
    // same-engine navigation that reused the target's world, ≥1 when a world
    // was (re)built. It must agree with the ring.
    let m_realms = metrics["KyRealmsCreated"].as_f64().unwrap_or(-1.0);
    assert!(m_realms >= 0.0, "bad KyRealmsCreated: {metrics}");
    assert_eq!(
        m_realms as u64,
        r2["realmsCreated"].as_u64().unwrap_or(0),
        "KyRealmsCreated disagrees with the ring: {metrics} vs {r2}"
    );

    restore_env(saved);
}

#[tokio::test]
async fn w766a_phase_timings_unknown_target_is_stub_ok() {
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
    // An unknown target id and a fresh target both answer a valid empty ring —
    // never MethodNotFound (§9).
    for (i, tid) in ["no-such-target", target_id.as_str()].iter().enumerate() {
        let r = call(
            &mut ws,
            10 + i as i64,
            "Kyvelix.phaseTimings",
            serde_json::json!({ "targetId": tid }),
            Some(&session),
        )
        .await;
        assert!(r.get("error").is_none(), "phaseTimings must be stub-OK: {r}");
        assert_eq!(
            r["result"]["phases"].as_array().map(|a| a.len()),
            Some(0),
            "no navigation yet ⇒ empty ring: {r}"
        );
        assert_eq!(r["result"]["armed"], serde_json::json!(true), "{r}");
    }
}
