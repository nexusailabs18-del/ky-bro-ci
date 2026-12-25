//! KYVELIX-WKA53 — the two WKA51 recall fixes, pinned.
//!
//! WKA51 diagnosed two independent causes of "we return a strict subset of
//! Chrome's text":
//!
//! 1. **asos.com** escalated correctly, but the WKA34 tier-0 text freeze was
//!    gated on `st.skipped`, so an ESCALATED target could serve LESS text than
//!    its own pre-JS arena (1,566 vs 1,590 — the W723A nav deadline cut
//!    hydration mid-flight). The freeze is now `st.tier0_chars > 0` and the
//!    tier-0 extraction is cached for the escalated lane too, so
//!    `max(live, tier-0)` holds for both lanes.
//! 2. **sephora.com** was judged `sufficient:payload` on the strength of
//!    `application/ld+json` SEO metadata (2,208 ch) and had ALL page JS
//!    skipped on a client-rendered page (326 ch). JSON-LD is no longer a
//!    *framework* payload hint (it stays in the generic `payload_hint`, so it
//!    can still be served as `json`), so a JSON-LD-only page escalates.
//!
//! Three properties are pinned here:
//!
//! * `escalated_never_shrinks` — a page whose JS deletes its SSR text still
//!   answers its own tier-0 text (fails before WKA53: 0).
//! * `jsonld_alone_is_not_sufficient` — JSON-LD alone never buys a skip.
//! * `payload_never_merged_into_text` — payload content appears in `json`,
//!   never in `text`.
//! * `sliced_probe_fires_inside_a_long_bundle` (WKA53 + WKA55) — the plateau
//!   probe runs INSIDE one long page-JS eval, not only between scripts.
//! * `skipped_tier0_is_authoritative` (WKA59) — once the deferred JS DOM is
//!   materialised (any `document.readyState` poll, which is what
//!   `kyvelix scrape` does), a SKIPPED target still serves its visibility-
//!   filtered tier-0 text instead of the longer pristine DOM text.
//!
//! Env is process-global; the fixtures set identical values in every test, so
//! the three cases are order- and thread-independent (the workspace still runs
//! `--test-threads=1`).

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

fn pick_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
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

/// Extraction mode + the tier-0 gate at its production defaults. The fixture
/// HTML is far below the 16 KiB deferral crossover, so `MIN=0` keeps every
/// qualifying page on the tier-0 lane (same convention as
/// `w431a_native_fastpath.rs`). Every value is written identically by all
/// three tests.
fn prepare_env() {
    std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");
    std::env::set_var("KYVELIX_NATIVE_FASTPATH_MIN", "0");
    // Production defaults — explicitly cleared so a developer shell can never
    // change what these tests assert.
    for k in [
        "KYVELIX_TEXTFIRST",
        "KYVELIX_TIER0_MIN_CHARS",
        "KYVELIX_TIER0_MIN_RATIO",
        "KYVELIX_TIER0_PAYLOAD_TEXT",
        "KYVELIX_TIER0_PAYLOAD_MIN_CHARS",
        "KYVELIX_NAV_DEADLINE_MS",
        "KYVELIX_NATIVE_FASTPATH",
    ] {
        std::env::remove_var(k);
    }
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

    async fn set_content(&mut self, html: &str) {
        let r = self
            .call(
                "Page.setDocumentContent",
                json!({ "frameId": self.target_id, "html": html }),
            )
            .await;
        assert!(r.get("error").is_none(), "setDocumentContent: {r}");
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
        assert!(r.get("error").is_none(), "Kyvelix.extract error: {r}");
        r["result"].clone()
    }

    async fn tier0(&mut self) -> Value {
        let r = self.call("Kyvelix.textFirstStats", json!({})).await;
        assert!(r.get("error").is_none(), "textFirstStats error: {r}");
        r["result"].clone()
    }
}

fn chars(v: &Value) -> usize {
    v.as_str().map(|s| s.chars().count()).unwrap_or(0)
}

/// 1,200-ish chars of server-rendered text + a page script that deletes it +
/// enough padding that the tier-0 ratio (`text / html`) lands under 0.015, so
/// the gate escalates (`ThinRatio`) exactly like asos/sephora do.
fn escalated_fixture() -> String {
    let para = "Server rendered paragraph text that the page script deletes before any scraper reads it. ";
    let mut body = String::from("<h1>Escalated recall fixture</h1>");
    while body.chars().count() < 1_200 {
        body.push_str("<p>");
        body.push_str(para);
        body.push_str("</p>");
    }
    // 40 KB inline bundle whose only effect is to wipe the SSR tree (the
    // Pages-Router / hydration-cut shape).
    let mut js = String::from(
        "(function(){window.__wka53_wiped=1;try{var b=document.body;while(b.firstChild){b.removeChild(b.firstChild)}}catch(e){try{document.body.innerHTML=''}catch(_){}}})();/*",
    );
    while js.len() < 40_000 {
        js.push_str("bundle padding ");
    }
    js.push_str("*/");
    let mut pad = String::from("<!--");
    while pad.len() < 90_000 {
        pad.push_str("ratio padding ");
    }
    pad.push_str("-->");
    format!(
        "<!doctype html><html><head><title>Escalated recall</title></head><body>{body}{pad}\
         <script>{js}</script></body></html>"
    )
}

#[tokio::test]
async fn escalated_never_shrinks() {
    prepare_env();
    let ws_url = start_server().await;
    let mut c = Client::connect(&ws_url).await;
    c.set_content(&escalated_fixture()).await;

    let st = c.tier0().await;
    assert_eq!(st["skipped"], json!(false), "fixture must ESCALATE: {st}");
    assert_eq!(st["reason"], json!("text-thin:ratio"), "gate verdict: {st}");
    let tier0_chars = st["tier0_chars"].as_u64().unwrap_or(0) as usize;
    assert!(tier0_chars >= 1_000, "fixture tier-0 text too small: {st}");

    // The page JS really did delete the SSR tree: the live DOM is empty.
    let paras = c.eval("document.querySelectorAll('p').length").await;
    assert_eq!(paras, json!(0), "fixture script did not wipe the SSR tree");
    let live_text = chars(&c.eval("document.body.innerText").await);
    assert_eq!(live_text, 0, "live DOM still has text; the freeze is untested");

    // WKA53 fix 1: an escalated target answers at least its own tier-0 text
    // (`max(live, tier-0)`). Before the fix this returned 0.
    let ex = c.extract(json!({})).await;
    assert_eq!(ex["deferred_js_dom"], json!(false), "escalated lane: {ex}");
    let served = chars(&ex["text"]);
    assert!(
        served >= tier0_chars,
        "escalation SHRANK the text: served {served} < tier-0 {tier0_chars}\n{ex}"
    );
    assert!(served >= 1_000, "served text: {served}\n{ex}");

    // ...and the same holds for the reply shape `kyvelix scrape` sends
    // (`ssr_json` only ADDS the `json` member; it must not bypass the freeze —
    // sephora.com answered 0 ch on the CLI path before this).
    let exj = c.extract(json!({ "ssr_json": true })).await;
    let served_j = chars(&exj["text"]);
    assert!(
        served_j >= tier0_chars,
        "ssr_json path SHRANK the text: served {served_j} < tier-0 {tier0_chars}\n{exj}"
    );
    assert_eq!(exj["text"], ex["text"], "ssr_json must not change `text`");
}

/// A client-rendered page whose only "framework payload" is a JSON-LD block
/// (sephora's shape: 2,208 ch of schema.org, no `__NEXT_DATA__`/`__next_f`).
fn jsonld_only_fixture() -> String {
    let visible = "Browse our new arrivals, shop the season's best sellers and find the perfect gift for everyone on your list. ";
    let mut body = String::from("<h1>Seasonal store</h1><p>");
    while body.chars().count() < 300 {
        body.push_str(visible);
    }
    body.push_str("</p>");
    let ld = r#"{"@context":"https://schema.org","@type":"WebSite","name":"Seasonal store","description":"Browse our new arrivals, shop the season's best sellers and find the perfect gift for everyone on your list. Free shipping on orders over fifty dollars and easy returns within thirty days of purchase."}"#;
    let mut pad = String::from("<!--");
    while pad.len() < 30_000 {
        pad.push_str("ratio padding ");
    }
    pad.push_str("-->");
    format!(
        "<!doctype html><html><head><title>Seasonal store</title>\
         <script type=\"application/ld+json\">{ld}</script></head><body>{body}{pad}\
         <script>document.body.appendChild(document.createElement('section')).textContent='Client rendered content';</script>\
         </body></html>"
    )
}

#[tokio::test]
async fn jsonld_alone_is_not_sufficient() {
    prepare_env();
    let ws_url = start_server().await;
    let mut c = Client::connect(&ws_url).await;
    c.set_content(&jsonld_only_fixture()).await;

    let st = c.tier0().await;
    // Before the fix: `reason == "sufficient:payload"`, `skipped == true`,
    // `payload_text_chars == 2,208`-style JSON-LD count, and no page JS ran.
    assert_ne!(
        st["reason"], json!("sufficient:payload"),
        "JSON-LD SEO metadata must never buy a skip: {st}"
    );
    assert_eq!(st["skipped"], json!(false), "must escalate: {st}");
    assert_eq!(
        st["payload_text_chars"], json!(0),
        "no framework payload may be scanned for a JSON-LD-only page: {st}"
    );
    assert_eq!(st["payload_hint"], json!(true), "generic hint still fires: {st}");

    // The page escalated, so its own script ran and the text is at least the
    // tier-0 text (WKA53 fix 1 keeps the pre-JS arena as a floor).
    let tier0_chars = st["tier0_chars"].as_u64().unwrap_or(0) as usize;
    assert!(tier0_chars >= 200, "fixture tier-0 text: {st}");
    let ex = c.extract(json!({})).await;
    assert_eq!(ex["deferred_js_dom"], json!(false), "escalated lane: {ex}");
    let served = chars(&ex["text"]);
    assert!(served >= tier0_chars, "served {served} < tier-0 {tier0_chars}\n{ex}");
    let page_text = ex["text"].as_str().unwrap_or("");
    assert!(
        page_text.contains("Seasonal store"),
        "escalated extraction lost the SSR text: {page_text}"
    );
}

/// The genuine skip case: a real `__NEXT_DATA__` payload carries the content,
/// the visible text is thin by ratio but not a shell (≥ 2,000 ch).
fn next_data_fixture() -> String {
    let mut body = String::from("<h1>Hydrated catalogue</h1>");
    let line = "Every catalogue entry is rendered from the hydration payload, not from this thin visible text. ";
    while body.chars().count() < 2_100 {
        body.push_str("<p>");
        body.push_str(line);
        body.push_str("</p>");
    }
    let mut content = String::from("PAYLOADMARKER ");
    while content.len() < 600 {
        content.push_str("payload only catalogue content ");
    }
    let payload = json!({
        "props": { "pageProps": {
            "title": "Hydrated catalogue",
            "body": content,
        }}
    });
    let mut pad = String::from("<!--");
    while pad.len() < 150_000 {
        pad.push_str("ratio padding ");
    }
    pad.push_str("-->");
    format!(
        "<!doctype html><html><head><title>Hydrated catalogue</title>\
         <script id=\"__NEXT_DATA__\" type=\"application/json\">{payload}</script>\
         </head><body>{body}{pad}</body></html>"
    )
}

#[tokio::test]
async fn payload_never_merged_into_text() {
    prepare_env();
    let ws_url = start_server().await;
    let mut c = Client::connect(&ws_url).await;
    c.set_content(&next_data_fixture()).await;

    let st = c.tier0().await;
    assert_eq!(st["skipped"], json!(true), "genuine payload page skips: {st}");
    assert_eq!(st["reason"], json!("sufficient:payload"), "gate verdict: {st}");
    assert_eq!(st["payload_driven"], json!(true), "payload drove the skip: {st}");
    let tier0_chars = st["tier0_chars"].as_u64().unwrap_or(0) as usize;

    let ex = c.extract(json!({})).await;
    assert_eq!(ex["deferred_js_dom"], json!(true), "skip lane: {ex}");
    assert_eq!(ex["payload_text"], json!(true), "payload marker: {ex}");
    let j = &ex["json"];
    assert!(
        j["chars"].as_u64().unwrap_or(0) > 0,
        "payload content must be served as `json`: {ex}"
    );
    let payload_text = j["text"].as_str().unwrap_or("");
    assert!(
        payload_text.contains("PAYLOADMARKER"),
        "payload text missing: {payload_text}"
    );
    // ...and it must never leak into the visible text.
    let text = ex["text"].as_str().unwrap_or("");
    assert!(!text.contains("PAYLOADMARKER"), "payload merged into text: {text}");
    assert!(!text.contains("payload only catalogue"), "payload merged into text: {text}");
    assert!(
        text.contains("Hydrated catalogue"),
        "visible text lost: {text}"
    );
    assert_eq!(
        chars(&ex["text"]),
        tier0_chars,
        "skip lane serves its tier-0 text unchanged"
    );
}

/// A page whose tier-0 text is thin by ratio, carries a real `__NEXT_DATA__`
/// payload (⇒ skip) and whose inline script then ADDS ~5 KB of text when the
/// deferred JS DOM is materialised — the WKA59 shape (wiki: pristine 14,502 vs
/// visibility-filtered 9,931).
fn skip_then_grow_fixture() -> String {
    let mut body = String::from("<h1>Hydrated catalogue</h1>");
    let line = "Every catalogue entry is rendered from the hydration payload, not from this thin visible text. ";
    while body.chars().count() < 2_100 {
        body.push_str("<p>");
        body.push_str(line);
        body.push_str("</p>");
    }
    let mut content = String::from("PAYLOADMARKER ");
    while content.len() < 600 {
        content.push_str("payload only catalogue content ");
    }
    let payload = json!({ "props": { "pageProps": { "title": "Hydrated catalogue", "body": content } } });
    // The late, materialised DOM is LONGER than the tier-0 text — that is the
    // whole point: a length-only rule would hand back this pristine text.
    let mut grow = String::from("(function(){var d=document.createElement('div');d.id='late';var s='';for(var i=0;i<60;i++){s+='Late client rendered catalogue paragraph that only exists after the JS DOM is materialized. ';}d.textContent=s;document.body.appendChild(d);})();");
    while grow.len() < 2_000 {
        grow.push(' ');
    }
    let mut pad = String::from("<!--");
    while pad.len() < 150_000 {
        pad.push_str("ratio padding ");
    }
    pad.push_str("-->");
    format!(
        "<!doctype html><html><head><title>Hydrated catalogue</title>\
         <script id=\"__NEXT_DATA__\" type=\"application/json\">{payload}</script>\
         </head><body>{body}{pad}<script>{grow}</script></body></html>"
    )
}

#[tokio::test]
async fn skipped_tier0_is_authoritative() {
    prepare_env();
    let ws_url = start_server().await;
    let mut c = Client::connect(&ws_url).await;
    c.set_content(&skip_then_grow_fixture()).await;

    let st = c.tier0().await;
    assert_eq!(st["skipped"], json!(true), "fixture must SKIP: {st}");
    let tier0_chars = st["tier0_chars"].as_u64().unwrap_or(0) as usize;
    assert!(tier0_chars >= 2_000, "fixture tier-0 text: {st}");

    // Before any materialisation the reply is the cached tier-0 extraction.
    let ex1 = c.extract(json!({})).await;
    assert_eq!(chars(&ex1["text"]), tier0_chars, "early skip reply: {ex1}");

    // A `readyState` poll (exactly what `kyvelix scrape` does) materialises the
    // deferred JS DOM and runs the page's own script, which ADDS text.
    let rs = c.eval("document.readyState").await;
    assert_eq!(rs, json!("complete"), "materialise: {rs}");
    let live = chars(&c.eval("document.body.innerText").await);
    assert!(
        live > tier0_chars,
        "fixture's materialised DOM must be LONGER (live {live} vs tier-0 {tier0_chars})"
    );

    // WKA59: a skipped target's text is authoritative — the tier-0 (visibility
    // filtered) extraction wins even though the live DOM is longer.
    let ex2 = c.extract(json!({})).await;
    assert_eq!(
        chars(&ex2["text"]),
        tier0_chars,
        "SKIPPED target served the longer pristine DOM text (live {live})\n{ex2}"
    );
    assert_eq!(ex2["text"], ex1["text"], "late skip reply must equal the early one");
    // The same holds for the CLI's reply shape.
    let ex3 = c.extract(json!({ "ssr_json": true })).await;
    assert_eq!(ex3["text"], ex1["text"], "ssr_json reply shape: {ex3}");
}

/// 1,200 ch of SSR text + a bundle that burns ~6 s WITHOUT touching the DOM +
/// a second script that would leave a marker. The tier-0 ratio forces
/// escalation, so the WKA55 sliced eval must probe INSIDE the first bundle and
/// cut it (a between-script-only probe cannot see a single long eval).
fn long_bundle_fixture() -> String {
    let para = "Server rendered paragraph text that the page script leaves untouched while it spins. ";
    let mut body = String::from("<h1>Sliced bundle fixture</h1>");
    while body.chars().count() < 1_200 {
        body.push_str("<p>");
        body.push_str(para);
        body.push_str("</p>");
    }
    let mut spin = String::from(
        "(function(){var t=Date.now();while(Date.now()-t<6000){};})();",
    );
    while spin.len() < 20_000 {
        spin.push_str("/*spin padding*/");
    }
    let mut pad = String::from("<!--");
    while pad.len() < 90_000 {
        pad.push_str("ratio padding ");
    }
    pad.push_str("-->");
    format!(
        "<!doctype html><html><head><title>Sliced bundle</title></head><body>{body}{pad}\
         <script>{spin}</script>\
         <script>window.__wka53_second_script=1;</script></body></html>"
    )
}

#[tokio::test]
async fn sliced_probe_fires_inside_a_long_bundle() {
    prepare_env();
    let ws_url = start_server().await;
    let mut c = Client::connect(&ws_url).await;
    c.set_content(&long_bundle_fixture()).await;

    let st = c.tier0().await;
    assert_eq!(st["skipped"], json!(false), "fixture must ESCALATE: {st}");
    let tier0_chars = st["tier0_chars"].as_u64().unwrap_or(0) as usize;
    // WKA53/WKA55: the probe ran INSIDE the bundle (the between-script probe
    // alone reports exactly 1 probe, and only after the whole 6 s eval).
    let probes = st["plateau_probes"].as_u64().unwrap_or(0);
    assert!(
        probes >= 2,
        "in-eval plateau probe did not fire (probes {probes}): {st}"
    );
    assert_eq!(st["plateau_stopped"], json!(true), "plateau stop: {st}");
    // The lane was abandoned, so the SECOND script never ran.
    let second = c.eval("String(window.__wka53_second_script)").await;
    assert_eq!(second, json!("undefined"), "the lane was not abandoned: {second}");
    // ...and the text is still at least the tier-0 text (WKA53 rule).
    let ex = c.extract(json!({})).await;
    assert!(
        chars(&ex["text"]) >= tier0_chars,
        "served {} < tier-0 {tier0_chars}\n{ex}",
        chars(&ex["text"])
    );
}
