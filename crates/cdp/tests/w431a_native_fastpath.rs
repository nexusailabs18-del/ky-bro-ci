//! KYVELIX-W431A — native extraction fast path + lazy JS DOM materialization.
//!
//! Drives the in-process CDP server exactly like a stock client:
//!
//! 1. extraction mode + a no-script page => the eager `__kyvelix_load_document`
//!    JS shim is deferred (`Kyvelix.extract` answers natively, `deferred_js_dom`
//!    true) while the Rust DOM already serves `DOM.getDocument`;
//! 2. the first `Runtime.evaluate` materializes the shim on demand, so page JS
//!    sees a normal `document`/`window` and the extraction is unchanged;
//! 3. a page with `<script>` never defers (unchanged JS path);
//! 4. `__kyvelix_dom_native_extract` extracts a supplied HTML string with no
//!    JS DOM at all (W422A hook surface).
//!
//! Env is process-global, so this test binary sets it once (tests run with
//! `--test-threads=1` per the workspace rule).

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

const PAGE: &str = r#"<!doctype html><html><head><title>W431A Fixture</title>
<style>body{margin:0;padding:0}</style></head><body>
<h1 id="h">Native Fast Path</h1>
<div class="hide" style="display:none">HIDDEN_TOKEN</div>
<p class="body">Visible paragraph with <a href="/one">one</a> and
<a href="https://example.org/two">two</a> links.</p>
<ul><li>alpha</li><li>beta</li></ul>
</body></html>"#;

fn pick_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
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
        // Enable the domains a stock client enables before navigating.
        for m in ["Page.enable", "Runtime.enable", "DOM.enable"] {
            c.call(m, json!({})).await;
        }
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

    async fn set_content(&mut self, html: &str) -> Value {
        self.call(
            "Page.setDocumentContent",
            json!({ "frameId": self.target_id, "html": html }),
        )
        .await
    }

    async fn eval(&mut self, expr: &str) -> Value {
        let r = self
            .call(
                "Runtime.evaluate",
                json!({ "expression": expr, "returnByValue": true, "awaitPromise": true }),
            )
            .await;
        r["result"]["result"]["value"].clone()
    }

    async fn extract(&mut self, params: Value) -> Value {
        let r = self.call("Kyvelix.extract", params).await;
        if let Some(e) = r.get("error") {
            panic!("Kyvelix.extract error: {e}");
        }
        r["result"].clone()
    }
}

/// One test body: the tests share the process-global env, so they are ordered
/// by this single `#[tokio::test]` (avoids cross-test env races).
#[tokio::test]
async fn w431a_native_fast_path_and_lazy_materialization() {
    std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");
    std::env::remove_var("KYVELIX_NATIVE_FASTPATH");
    // The fixture is far below the 16 KiB deferral threshold; 0 defers every
    // qualifying page (see `native_fastpath::min_bytes`).
    std::env::set_var("KYVELIX_NATIVE_FASTPATH_MIN", "0");
    let (_port, ws_url) = start_server().await;
    let mut c = Client::connect(&ws_url).await;

    // ---- 1. no-script page: JS DOM deferred, native extraction answers ----
    c.set_content(PAGE).await;
    let ex = c.extract(json!({})).await;
    assert_eq!(ex["ok"], json!(true), "extract: {ex}");
    assert_eq!(ex["deferred_js_dom"], json!(true), "JS shim must be deferred: {ex}");
    assert_eq!(ex["title"], json!("W431A Fixture"));
    assert_eq!(ex["has_scripts"], json!(false));
    let text = ex["text"].as_str().unwrap();
    assert!(text.contains("Native Fast Path"), "text: {text}");
    assert!(text.contains("Visible paragraph"), "text: {text}");
    assert!(!text.contains("HIDDEN_TOKEN"), "inline hidden subtree leaked: {text}");
    let links = ex["links"].as_array().unwrap();
    assert_eq!(links.len(), 2, "links: {links:?}");
    assert_eq!(links[0]["href"], json!("/one"));
    // about:blank (the setContent target URL) is a non-hierarchical base, so a
    // root-relative href stays unresolved — same as `dom::resolve_url_into`.
    assert!(links[0]["resolved"].is_null(), "unexpected resolve: {links:?}");
    assert_eq!(links[1]["resolved"], json!("https://example.org/two"));
    // An explicit base_url (option path, still no JS DOM) resolves it.
    let exb = c.extract(json!({ "base_url": "http://h/" })).await;
    assert_eq!(exb["deferred_js_dom"], json!(true), "base_url path deferred: {exb}");
    assert_eq!(exb["links"][0]["resolved"], json!("http://h/one"));

    // The Rust DOM already serves the DOM domain (no JS DOM involved).
    let doc = c.call("DOM.getDocument", json!({ "depth": -1 })).await;
    let root = &doc["result"]["root"];
    assert!(root["childNodeCount"].as_i64().unwrap_or(0) > 0, "DOM.getDocument: {doc}");
    let html = c
        .call("DOM.getOuterHTML", json!({ "nodeId": root["nodeId"] }))
        .await;
    let outer = html["result"]["outerHTML"].as_str().unwrap_or("");
    assert!(outer.contains("Native Fast Path"), "outerHTML: {outer}");

    // ---- 2. first Runtime.evaluate materializes the shim on demand ----
    let title = c.eval("document.title").await;
    assert_eq!(title, json!("W431A Fixture"), "materialized document.title");
    let inner = c.eval("document.body.innerText").await;
    let inner = inner.as_str().unwrap_or("");
    assert!(inner.contains("Visible paragraph"), "innerText: {inner}");
    assert!(!inner.contains("HIDDEN_TOKEN"), "innerText leaked hidden: {inner}");
    let qs = c.eval("document.querySelectorAll('a').length").await;
    assert_eq!(qs, json!(2), "querySelectorAll in materialized shim");

    // ---- 3. extraction parity after materialization (same arena) ----
    let ex2 = c.extract(json!({})).await;
    assert_eq!(ex2["deferred_js_dom"], json!(false), "materialized: {ex2}");
    assert_eq!(ex2["text"], ex["text"], "text changed after materialization");
    assert_eq!(ex2["title"], ex["title"]);
    // Node ids may be renumbered by the W349A mirror rebuild (the JS shim's
    // serialization differs from the navigation parse); the payload must not.
    let strip = |v: &Value| -> Vec<Value> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|l| json!({ "href": l["href"], "resolved": l["resolved"], "text": l["text"] }))
            .collect()
    };
    assert_eq!(strip(&ex2["links"]), strip(&ex["links"]), "links changed after materialization");
    assert_eq!(ex2["attrs"].as_array().unwrap().len(), ex["attrs"].as_array().unwrap().len());

    // ---- 4. script page never defers (unchanged JS path) ----
    let script_page = "<html><head><title>S</title></head><body><div id=out>pre</div>\
         <script>document.getElementById('out').textContent='post-script';</script></body></html>";
    c.set_content(script_page).await;
    let ex3 = c.extract(json!({})).await;
    assert_eq!(ex3["has_scripts"], json!(true), "script page: {ex3}");
    assert_eq!(ex3["deferred_js_dom"], json!(false), "script page must not defer: {ex3}");
    // the JS path ran the inline script, so the mirror-synced arena (or the JS
    // DOM) shows the post-script content for a client that reads JS.
    let post = c.eval("document.getElementById('out').textContent").await;
    assert_eq!(post, json!("post-script"));

    // ---- 5. W422A host fn: extract a supplied HTML string, no JS DOM ----
    let raw = c
        .call(
            "Runtime.evaluate",
            json!({
                "expression": "typeof (globalThis[Symbol.for('kyvelix.internal')]||{}).__kyvelix_dom_native_extract",
                "returnByValue": true,
            }),
        )
        .await;
    assert_eq!(raw["result"]["result"]["value"], json!("function"), "host fn missing: {raw}");
    let raw = c
        .call(
            "Runtime.evaluate",
            json!({
                "expression": "(globalThis[Symbol.for('kyvelix.internal')]).__kyvelix_dom_native_extract(JSON.stringify({html:'<html><head><title>H</title></head><body><p>hello</p><a href=/x>x</a></body></html>', base_url:'http://h/'}))",
                "returnByValue": true,
            }),
        )
        .await;
    let host = raw["result"]["result"]["value"].clone();
    assert_eq!(host["ok"], json!(true), "host fn: {host}");
    assert_eq!(host["title"], json!("H"));
    assert_eq!(host["links"][0]["resolved"], json!("http://h/x"));
    assert_eq!(host["has_scripts"], json!(false));

    // ---- 6. opt-out (KYVELIX_NATIVE_FASTPATH=0) keeps the eager JS path ----
    std::env::set_var("KYVELIX_NATIVE_FASTPATH", "0");
    c.set_content(PAGE).await;
    let ex4 = c.extract(json!({})).await;
    assert_eq!(ex4["deferred_js_dom"], json!(false), "fast path opt-out: {ex4}");
    assert_eq!(ex4["text"], ex["text"], "opt-out extraction parity");
    assert_eq!(strip(&ex4["links"]), strip(&ex["links"]), "opt-out link parity");
    std::env::remove_var("KYVELIX_NATIVE_FASTPATH");

    // ---- 7. fast path again after opt-out cleared (env read live) ----
    c.set_content(PAGE).await;
    let ex5 = c.extract(json!({})).await;
    assert_eq!(ex5["deferred_js_dom"], json!(true), "fast path re-enabled: {ex5}");
    assert_eq!(ex5["text"], ex["text"]);
}