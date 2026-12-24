//! KYVELIX-W751A — prelude regressions for the W748A-diagnosed defects.
//!
//! All four fixes live in `crates/cdp/src/prelude.js` (shipped through the
//! embedded bytecode), so these tests drive the REAL prelude inside a real
//! QuickJS realm through the CDP server:
//!
//! 1. `__kyClassicImportAttrs` rewrote a member/method named `import`
//!    (`static import(N,g){…}` — Polymer's legacy static, YouTube's 8.78 MB
//!    bundle) into import-attributes syntax and the whole classic script then
//!    failed to COMPILE. Expression-position guard: not after `.`/`#`, not
//!    after `static|get|set|async`, not `) {`.
//! 2. `__kyClassicEval` retries ONCE with the un-rewritten source when the
//!    rewritten source fails to compile (a SyntaxError runs nothing, so the
//!    retry cannot replay an effect).
//! 3. `__kyRunScript` counts compile failures and (extraction/perf only)
//!    emits a diagnostic line instead of letting the page's own error handler
//!    hide them.
//! 4. `script.src` set AFTER `appendChild` prepares the script (html spec
//!    "prepare the script element" from the `src` attribute change steps).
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

/// Boot a server, navigate to `data_url`, evaluate `expr`, return its value.
async fn boot_and_eval(data_url: &str, expr: &str) -> serde_json::Value {
    boot_and_eval_full(data_url, expr).await.0
}

/// Boot a server, navigate to `data_url`, then call `method` with `params` on
/// the page session. Returns (the method's result, the page's websocket).
async fn boot_and_call(
    data_url: &str,
    method: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    let ws_url = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let session = nav_to(&mut ws, data_url).await;
    call(&mut ws, 20, method, params, Some(&session)).await
}

/// Create a target, attach, enable the domains, navigate, return the session.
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

async fn boot_and_eval_full(data_url: &str, expr: &str) -> (serde_json::Value, ()) {
    let ws_url = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let session = nav_to(&mut ws, data_url).await;
    let v = eval_value(&mut ws, &session, 6, expr).await;
    (v, ())
}

fn page_url(html: &str) -> String {
    format!("data:text/html,{}", pct(html))
}

/// W751A fix 1 (+ the classifier of fix 2): the classic-script import
/// rewriter must only rewrite DYNAMIC IMPORT in expression position, and every
/// rewritten result must still compile.
#[tokio::test]
async fn classic_import_rewriter_expression_position_guard() {
    // Each case: [name, source, must-stay-verbatim]
    let expr = r#"(() => {
      const I = globalThis[Symbol.for('kyvelix.internal')];
      const rw = I.__kyClassicImportAttrs;
      if (typeof rw !== 'function') return JSON.stringify({ error: 'rewriter not published' });
      const cases = [
        // Polymer's legacy static — YouTube's bundle (W748A bisect). The
        // pre-W751A rewriter produced `static globalThis[...].fn(N,g){}`,
        // i.e. `SyntaxError: expecting ';'` for the WHOLE script.
        ['static-method', 'class A{static import(N,g){return N}}', 1],
        ['instance-method', 'class B{import(N,g){return N}}', 1],
        ['static-get-then-static-import', 'var R=class extends HTMLElement{static get observedAttributes(){return["id"]}static import(N,g){return N?(N=g):N}}', 1],
        ['member-call', 'var o={import:function(a,b){return a}};o.import(1,2)', 1],
        ['member-call-dot', 'var p={import:function(a,b){return a}};p.import(1,2)', 1],
        ['method-shorthand', 'var q={import(a,b){return a}}', 1],
        ['private-method', 'class C{#import(a,b){return a}}', 1],
        ['static-async', 'class D{static async import(a,b){return a}}', 1],
        ['getter', 'var r={get import(){return 1},set import(v){}}', 1],
        ['one-arg-dynamic', 'import("./m.js")', 1],
        ['string-literal', 'var s="import(x,{with:{type:\'json\'}})";', 1],
        ['comment', '/* static import(a,b){} */ var v=1;', 1],
        // The genuine form the rewrite exists for: must be rewritten and the
        // result must still compile.
        ['two-arg-dynamic', 'import("./m.json",{with:{type:"json"}})', 0],
        ['two-arg-spaced', 'var x = import ( "./m.json" , { with : { type : "json" } } );', 0]
      ];
      const out = [];
      for (const [name, src, keep] of cases) {
        const got = rw(src);
        const changed = got !== src;
        let compiles = true, msg = '';
        try { new Function(got); } catch (e) { compiles = false; msg = String(e && e.message || e); }
        out.push({ name, changed, unchanged: got === src, compiles, msg:
          msg.slice(0, 120), dyn: got.indexOf('__kyvelix_dyn_import') >= 0 });
        if (keep === 1 && changed) out[out.length - 1].BAD_UNCHANGED = true;
        if (keep === 0 && !out[out.length - 1].dyn) out[out.length - 1].BAD_REWRITE = true;
        if (!compiles) out[out.length - 1].BAD_COMPILE = true;
      }
      return JSON.stringify(out);
    })()"#;
    let v = boot_and_eval(&page_url("<html><body>w751a</body></html>"), expr).await;
    let s = v.as_str().expect("rewriter result must be a JSON string");
    let rows: serde_json::Value = serde_json::from_str(s).unwrap();
    let arr = rows.as_array().expect("array");
    assert!(!arr.is_empty(), "no rewriter rows: {rows}");
    for row in arr {
        let name = row["name"].as_str().unwrap_or("?");
        assert!(
            row.get("BAD_COMPILE").is_none(),
            "W751A: rewritten source for `{name}` no longer compiles ({}): {row}",
            row["msg"]
        );
        assert!(
            row.get("BAD_UNCHANGED").is_none(),
            "W751A: `{name}` is a METHOD/member named import — it must stay verbatim: {row}"
        );
        assert!(
            row.get("BAD_REWRITE").is_none(),
            "W751A: `{name}` is a genuine two-argument dynamic import — it must be rewritten: {row}"
        );
    }
    // The two genuine dynamic-import rows must both be rewritten.
    let rewritten: Vec<&str> = arr
        .iter()
        .filter(|r| r["dyn"] == serde_json::Value::Bool(true))
        .map(|r| r["name"].as_str().unwrap_or("?"))
        .collect();
    assert_eq!(
        rewritten,
        vec!["two-arg-dynamic", "two-arg-spaced"],
        "exactly the genuine two-argument dynamic imports are rewritten"
    );
}

/// W751A fix 2: a rewritten source that fails to COMPILE must not zero the
/// script — `__kyClassicEval` retries once with the original source. Driven
/// through a real classic script: `class A{static import(N,g){…}}` (the exact
/// YouTube shape) plus a following statement that must run.
#[tokio::test]
async fn classic_eval_retries_original_source_on_compile_failure() {
    let html = "<html><body><p>w751a</p><script>window.__ran=[];</script>\
                <script>class A{static import(N,g){return N}};window.__ran.push('a1');</script>\
                <script>var o={import:function(a,b){return a+b}};window.__ran.push('m:'+o.import(1,2));</script>\
                <script>window.__ran.push('tail');</script></body></html>";
    let v = boot_and_eval(
        &page_url(html),
        // A class declared in a classic global script lands in the global
        // LEXICAL environment, not on `window` — read it by bare name.
        "JSON.stringify({ ran: (window.__ran||[]), staticType: (function(){ try { return typeof A.import; } catch (e) { return 'no-A'; } })() })",
    )
    .await;
    let o: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(
        o["ran"],
        serde_json::json!(["a1", "m:3", "tail"]),
        "a method named `import` must not break compilation (W748A: YouTube) — got {o}"
    );
    assert_eq!(o["staticType"], "function", "A.import stays a static method");
}

/// W751A fix 3: a classic script that fails to COMPILE is counted and (in
/// extraction mode) surfaced, instead of being hidden by the page's handler.
#[tokio::test]
async fn classic_script_compile_failure_is_counted() {
    let html = "<html><body><p>w751a</p><script>window.onerror=function(){return true};</script>\
                <script>window.__before=1;var = ;</script>\
                <script>window.__after=1;</script></body></html>";
    let v = boot_and_eval(
        &page_url(html),
        "(function(){var I=globalThis[Symbol.for(\"kyvelix.internal\")]||{};return JSON.stringify({ \
           fails: I.__kyScriptCompileFails|0, errors: I.__kyScriptErrors|0, \
           last: I.__kyScriptLastFail||null, after: window.__after|0, before: window.__before|0 });})()",
    )
    .await;
    let o: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert!(
        o["fails"].as_i64().unwrap_or(0) >= 1,
        "a compile failure must be visible on the internal registry — {o}"
    );
    assert_eq!(o["after"], 1, "the next script still runs — {o}");
    assert_eq!(
        o["before"], 0,
        "a script that fails to COMPILE runs nothing (so the retry in fix 2 cannot replay an effect) — {o}"
    );
    assert!(
        o["last"]["msg"].as_str().unwrap_or("").len() > 0,
        "the last compile failure keeps its message — {o}"
    );
}

/// W751A fix 4: `script.src` set AFTER `appendChild` must prepare the script
/// (html spec: the `src` attribute change steps "prepare the script element"
/// when the element is connected and not started). Before the fix the element
/// was silently inert: no fetch, no `load`/`error` event — Chrome runs it.
/// `http://127.0.0.1:1/…` is refused instantly, so the observable contract
/// here is the queued `error` event (a task), which only fires if the
/// preparation ran at all.
#[tokio::test]
async fn script_src_after_append_prepares_the_script() {
    let html = "<html><head><script>\
        window.__ev=[];window.__started=null;\
        var s=document.createElement('script');\
        document.head.appendChild(s);\
        s.onload=function(){window.__ev.push('load')};\
        s.onerror=function(){window.__ev.push('error')};\
        s.src='http://127.0.0.1:1/w751a-missing.js';\
        window.__started = (s._kyStarted === true);\
      </script></head><body><p>w751a</p></body></html>";
    let v = boot_and_eval(
        &page_url(html),
        "(function(){return JSON.stringify({ ev: window.__ev||[], started: window.__started });})()",
    )
    .await;
    let o: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    let ev = o["ev"].as_array().cloned().unwrap_or_default();
    assert!(
        ev.iter().any(|e| e == "error") || ev.iter().any(|e| e == "load"),
        "a src set after appendChild must prepare the script (W748A fixture a5/b6): no event at all — {o}"
    );
    assert_eq!(
        ev.iter().filter(|e| *e == "error" || *e == "load").count(),
        1,
        "exactly one settlement event — {o}"
    );
}

/// W751A (W753A scope): the readiness barrier must answer `ready:true` for an
/// ordinary SETTLED script page. It used to answer `ready:false` for every
/// document containing a `<script>` — example.com included — so a poller
/// burned its whole budget and W740A counted 200/200 soak cycles as
/// ready-timeouts. `ready:false` now means "still busy" and carries a
/// `reason`; a deadline-abandoned navigation reports `ready:true` +
/// `deadline:true` instead of hanging.
#[tokio::test]
async fn ready_is_true_for_a_settled_script_page() {
    let html = "<html><body><p>ready-page</p>\
                <script>window.__a=1;</script>\
                <script>window.__b=2;</script>\
                <script>window.__c=(window.__a|0)+(window.__b|0);</script></body></html>";
    let resp = boot_and_call(&page_url(html), "Kyvelix.ready", serde_json::json!({})).await;
    let r = &resp["result"];
    assert!(r.get("error").is_none(), "Kyvelix.ready error: {resp}");
    assert_eq!(r["ok"], serde_json::json!(true), "reply: {r}");
    assert_eq!(r["has_scripts"], serde_json::json!(true), "reply: {r}");
    assert_eq!(
        r["ready"],
        serde_json::json!(true),
        "a settled script page must report ready:true (W753A) — reply: {r}"
    );
    assert_eq!(r["reason"], serde_json::json!(""), "no reason when ready — {r}");
    assert_eq!(r["pending"], serde_json::json!(0), "nothing pending — {r}");
    assert_eq!(r["deadline"], serde_json::json!(false), "not abandoned — {r}");
    assert_eq!(
        r["ready_state"],
        serde_json::json!("complete"),
        "readyState is complete — {r}"
    );
}

/// W751A: a script-free page keeps the arena-only answer (`native:true`) and
/// stays ready — the W468A fast path must not regress.
#[tokio::test]
async fn ready_is_true_and_native_for_a_script_free_page() {
    let html = "<html><body><p>static-page-text</p></body></html>";
    let resp = boot_and_call(&page_url(html), "Kyvelix.ready", serde_json::json!({})).await;
    let r = &resp["result"];
    assert_eq!(r["ok"], serde_json::json!(true), "reply: {r}");
    assert_eq!(r["has_scripts"], serde_json::json!(false), "reply: {r}");
    assert_eq!(r["native"], serde_json::json!(true), "reply: {r}");
    assert_eq!(r["ready"], serde_json::json!(true), "reply: {r}");
}
