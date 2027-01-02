//! KYVELIX-P1-13 — a tier-0 skip must not build a JS world.
//!
//! Before the fix `commit_navigation` called `get_or_create_js_runtime`
//! unconditionally, so a skipped page still paid the world build (WKA107:
//! 1,360-1,703 ms on four skip sites; `KYVELIX_MEM_DEBUG=1` printed 6
//! `[MEMDBG] world-stage` lines). The observable pinned here is the same fact
//! without log scraping: `Dispatcher::js_world_count()` stays at its pre-nav
//! value across a skipped commit, and only rises once a client actually
//! observes the JS DOM (`Runtime.evaluate` materializes the staged document,
//! the W431A/W723A contract).
//!
//! Env is process-global, so this binary sets it once and runs one test.

use std::sync::Arc;

use cdp::server::CdpServer;
use jsrt::backends::quickjs::QuickJsEngine;
use jsrt::engine::JsEngine;
use kyvelix_core::browser::BrowserImpl;
use kyvelix_core::event_bus::EventBus;
use kyvelix_core::scheduler::Scheduler;
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;

/// Static page: >200 visible chars, no `<script>`, no frames — the tier-0
/// verdict is `Sufficient`, so the gate skips it.
fn skip_page() -> String {
    let mut body = String::from(
        "<!doctype html><html><head><title>P113 Skip Fixture</title></head><body><h1>P113 marker</h1>",
    );
    for i in 0..12 {
        body.push_str(&format!(
            "<p>Paragraph {i} carries enough static prose for the tier-0 text gate to \
             answer Sufficient without running any page script at all.</p>"
        ));
    }
    body.push_str("</body></html>");
    body
}

/// Script page: the gate must NOT skip it, and its inline script must run.
const SCRIPT_PAGE: &str = "<!doctype html><html><head><title>S</title></head><body>\
     <div id=out>pre</div>\
     <script>document.getElementById('out').textContent='post-script';</script>\
     </body></html>";

fn pick_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn start_server() -> (Arc<CdpServer>, String) {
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
    // `start` consumes the Arc; keep the handle the test inspects.
    let _task = Arc::clone(&server).start();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    (server, ws_url)
}

async fn read_response<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>, expected_id: i64) -> Value
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use futures::StreamExt;
    while let Some(msg) = ws.next().await {
        let msg = msg.unwrap();
        if let Message::Text(t) = msg {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v.get("id") == Some(&Value::Number(expected_id.into())) {
                return v;
            }
        }
    }
    panic!("WebSocket closed before response for id {expected_id}");
}

struct Client {
    ws: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    next: i64,
    sid: String,
    target_id: String,
}

impl Client {
    /// Attach to a fresh `about:blank` target. Deliberately does NOT enable
    /// `Runtime`: `Runtime.enable` builds a world (`get_or_create_js_runtime`),
    /// which would mask the navigation-time assertion.
    async fn connect(ws_url: &str) -> Self {
        use futures::SinkExt;
        let (mut ws, _) = tokio_tungstenite::connect_async(ws_url).await.unwrap();
        ws.send(Message::Text(
            r#"{"id":1,"method":"Target.createTarget","params":{"url":"about:blank"}}"#.to_string(),
        ))
        .await
        .unwrap();
        let v = read_response(&mut ws, 1).await;
        let target_id = v["result"]["targetId"].as_str().expect("targetId").to_string();
        ws.send(Message::Text(format!(
            r#"{{"id":2,"method":"Target.attachToTarget","params":{{"targetId":"{target_id}","flatten":true}}}}"#
        )))
        .await
        .unwrap();
        let v = read_response(&mut ws, 2).await;
        let sid = v["result"]["sessionId"].as_str().expect("sessionId").to_string();
        let mut c = Self { ws, next: 100, sid, target_id };
        c.call("Page.enable", json!({})).await;
        c
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        use futures::SinkExt;
        let id = self.next;
        self.next += 1;
        self.ws
            .send(Message::Text(
                json!({ "id": id, "method": method, "params": params, "sessionId": self.sid })
                    .to_string(),
            ))
            .await
            .unwrap();
        read_response(&mut self.ws, id).await
    }

    async fn set_content(&mut self, html: &str) {
        let r = self
            .call(
                "Page.setDocumentContent",
                json!({ "frameId": self.target_id, "html": html }),
            )
            .await;
        assert!(r.get("error").is_none(), "setDocumentContent: {r}");
    }

    async fn extract(&mut self) -> Value {
        let r = self.call("Kyvelix.extract", json!({})).await;
        assert!(r.get("error").is_none(), "Kyvelix.extract: {r}");
        r["result"].clone()
    }

    async fn eval(&mut self, expr: &str) -> Value {
        let r = self
            .call(
                "Runtime.evaluate",
                json!({ "expression": expr, "returnByValue": true, "awaitPromise": true }),
            )
            .await;
        assert!(r.get("error").is_none(), "Runtime.evaluate: {r}");
        r["result"]["result"]["value"].clone()
    }
}

#[tokio::test]
async fn p113_skip_page_builds_no_js_world() {
    std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");
    // The fixture is small; 0 lets the skip gate see it (default 16 KiB).
    std::env::set_var("KYVELIX_NATIVE_FASTPATH_MIN", "0");
    // The two opt-in JS reveal passes are exempt from the gate by design.
    std::env::remove_var("KYVELIX_LAZY_REVEAL");
    std::env::remove_var("KYVELIX_REVEAL_CLICKS");

    let (server, ws_url) = start_server().await;
    let dispatcher = server.dispatcher();
    let mut c = Client::connect(&ws_url).await;

    // about:blank target creation commits nothing, so no world exists yet.
    let baseline = dispatcher.js_world_count().await;
    assert_eq!(baseline, 0, "a fresh about:blank target must have no world");

    // ---- skipped page: no world, frozen text served, document staged ----
    c.set_content(&skip_page()).await;
    let stats = c.call("Kyvelix.textFirstStats", json!({})).await;
    let stats = &stats["result"];
    assert_eq!(stats["skipped"], json!(true), "tier-0 must skip this page: {stats}");
    let worlds = dispatcher.js_world_count().await;
    assert_eq!(
        worlds, baseline,
        "a skipped tier-0 navigation must not create a JS world (P1-13)"
    );
    let ex = c.extract().await;
    assert_eq!(ex["ok"], json!(true), "extract: {ex}");
    assert_eq!(ex["deferred_js_dom"], json!(true), "document must stay staged: {ex}");
    let text = ex["text"].as_str().unwrap_or("");
    assert!(text.contains("P113 marker"), "frozen text: {text}");

    // ---- the staged document still materializes on first JS observation ----
    let title = c.eval("document.title").await;
    assert_eq!(title, json!("P113 Skip Fixture"), "materialized document.title");
    assert_eq!(
        dispatcher.js_world_count().await,
        baseline + 1,
        "the world is built on demand, not at navigation"
    );
    // The gates the shim reads must be installed with the materialized
    // document: a skipped navigation never ran the world block, so without the
    // bundle in `materialize_pending_js_document` the shim would take the slow
    // geometry path and blow the script budget (w668a_geom_fast).
    let flags = c
        .eval(
            "(() => { const I = globalThis[Symbol.for('kyvelix.internal')] || {}; \
             return [I.__kyExtractMode === true, I.__kyScrapeStubFast !== false, \
             I.__kyScrapeGeometry === true].join(','); })()",
        )
        .await;
    assert_eq!(
        flags,
        json!("true,true,true"),
        "materialized skip page must carry the scrape flags: {flags}"
    );
    let inner = c.eval("document.body.innerText").await;
    assert!(
        inner.as_str().unwrap_or("").contains("P113 marker"),
        "materialized document: {inner}"
    );

    // ---- control: a script page is not skipped and its script runs ----
    c.set_content(SCRIPT_PAGE).await;
    let stats = c.call("Kyvelix.textFirstStats", json!({})).await;
    assert_eq!(
        stats["result"]["skipped"],
        json!(false),
        "a script page must not be skipped: {stats}"
    );
    let ex = c.extract().await;
    assert_eq!(ex["has_scripts"], json!(true), "control page: {ex}");
    let post = c.eval("document.getElementById('out').textContent").await;
    assert_eq!(post, json!("post-script"), "page JS must still run on the JS path");
    assert_eq!(
        dispatcher.js_world_count().await,
        baseline + 1,
        "the control navigation reuses the one world"
    );
}
