//! KYVELIX-W84A — selector-engine regression tests (wave 84 agent A):
//! full `:has()` (relative selector LISTS, multi-compound anchoring at the
//! LEFTMOST compound, no nested :has, no pseudo-elements inside :has),
//! forgiving `:is()`/`:where()` lists, `&` ≡ `:scope` in the Selectors API,
//! and css-nesting in the shim's CSSOM + cascade (`&` desugar, nested
//! cssRules/insertRule/deleteRule, getComputedStyle through nested rules).
//!
//! Expected values were probed against Chrome-for-Testing 131.0.6778.33
//! (see /tmp/opencode/w84a-probe*.js during development).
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

/// Boot a fresh server, navigate to `data_url`, evaluate `expr`, return the value.
async fn boot_and_eval(data_url: &str, expr: &str) -> serde_json::Value {
    let ws_url = start_server().await;
    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let v = call(&mut ws, 1, "Target.createTarget", serde_json::json!({ "url": "about:blank" }), None).await;
    let target_id = v["result"]["targetId"].as_str().expect("targetId").to_string();
    let v = call(&mut ws, 2, "Target.attachToTarget", serde_json::json!({ "targetId": target_id, "flatten": true }), None).await;
    let session = v["result"]["sessionId"].as_str().expect("sessionId").to_string();
    let _ = call(&mut ws, 3, "Runtime.enable", serde_json::json!({}), Some(&session)).await;
    let _ = call(&mut ws, 4, "Page.enable", serde_json::json!({}), Some(&session)).await;
    let nav = call(&mut ws, 5, "Page.navigate", serde_json::json!({ "url": data_url }), Some(&session)).await;
    assert!(nav.get("error").is_none(), "Page.navigate error: {nav}");
    eval_value(&mut ws, &session, 6, expr).await
}

const PAGE_HTML: &str = r#"<html><body>
<div id=d1><p id=p1><span id=s1></span></p><b id=b1></b></div>
<div id=d2><span id=s2></span></div>
<section id=sec><div id=d3><i id=i1></i></div></section>
</body></html>"#;

fn page_url() -> String {
    format!("data:text/html,{}", pct(PAGE_HTML))
}

/// `:has()` with a relative selector LIST and multi-compound items — the
/// leading combinator anchors the LEFTMOST compound (Chrome 131 reference).
#[tokio::test]
async fn has_relative_list_and_anchoring() {
    let expr = r#"(() => {
        const q = (s) => { try { return [...document.querySelectorAll(s)].map(e => e.id || e.tagName.toLowerCase()).join(','); } catch (e) { return 'THROW ' + e.name; } };
        return JSON.stringify({
            list: q('div:has(> p, > b)'),            // d1
            gtMulti: q('div:has(> p span)'),         // d1
            gtMulti2: q('section:has(> div i)'),     // sec
            gtSingle: q('div:has(> span)'),          // d2
            descMulti: q('div:has(p span)'),         // d1
            anchorNotIncluded: q('div:has(div span)'), // ''
            plusMulti: q('p:has(+ b span)'),         // ''
            tilde: q('p:has(~ b)'),                  // p1
            nestedList: q('div:has(> p, span)'),     // d1,d2
            plus: q('p:has(+ b)'),                   // p1
            childInside: q('section:has(div > i)'),  // sec
        });
    })()"#;
    let v = boot_and_eval(&page_url(), expr).await;
    let o: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(
        o,
        serde_json::json!({
            "list": "d1", "gtMulti": "d1", "gtMulti2": "sec", "gtSingle": "d2",
            "descMulti": "d1", "anchorNotIncluded": "", "plusMulti": "",
            "tilde": "p1", "nestedList": "d1,d2", "plus": "p1", "childInside": "sec"
        })
    );
}

/// Invalid `:has()` forms must throw SyntaxError (Chrome 131 reference);
/// `:scope` inside `:has()` refers to the OUTER query/closest scope.
#[tokio::test]
async fn has_invalid_forms_and_scope_semantics() {
    let expr = r#"(() => {
        const q = (s) => { try { document.querySelectorAll(s); return 'ok'; } catch (e) { return 'THROW ' + e.name; } };
        return JSON.stringify({
            nestedHas: q('div:has(:has(span))'),
            notHas: q('div:has(:not(:has(span)))'),
            loneComb: q('div:has(>)'),
            trailingComb: q('div:has(p >)'),
            pseudoEl: q('div:has(::before)'),
            empty: q('div:has()'),
            commaEmpty: q('div:has(, p)'),
            hasScopeQs: (() => { try { return [...document.querySelectorAll('div:has(:scope > p)')].length; } catch (e) { return 'THROW'; } })(), // 0
            closestHasScope: (() => { const r = document.getElementById('s1').closest(':has(> :scope)'); return r ? r.id : 'null'; })(), // p1
        });
    })()"#;
    let v = boot_and_eval(&page_url(), expr).await;
    let o: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(
        o,
        serde_json::json!({
            "nestedHas": "THROW SyntaxError", "notHas": "THROW SyntaxError",
            "loneComb": "THROW SyntaxError", "trailingComb": "THROW SyntaxError",
            "pseudoEl": "THROW SyntaxError", "empty": "THROW SyntaxError",
            "commaEmpty": "THROW SyntaxError",
            "hasScopeQs": 0, "closestHasScope": "p1"
        })
    );
}

/// Forgiving `:is()`/`:where()` lists drop invalid items instead of throwing;
/// `:not()` stays non-forgiving; `:is()` takes complex selectors; `&` ≡ `:scope`.
#[tokio::test]
async fn forgiving_is_where_and_amp_scope() {
    let expr = r#"(() => {
        const q = (s) => { try { return [...document.querySelectorAll(s)].map(e => e.id || e.tagName.toLowerCase()).join(','); } catch (e) { return 'THROW ' + e.name; } };
        return JSON.stringify({
            isNsForgiven: q(':is(cp|coreProperties)'),   // ''
            isMixed: q(':is(cp|x, #d1)'),                 // d1
            isComplex: q(':is(div p)'),                   // p1
            isEmptyItem: q(':is(#d1,)'),                  // d1
            notNsThrows: q(':not(cp|x)'),                 // THROW
            whereNs: q(':where(cp|x, #d2)'),              // d2
            ampMatches: document.getElementById('d1').matches('&'), // true
            ampClosest: (() => { const r = document.getElementById('p1').closest('&'); return r ? r.id : 'null'; })(), // p1
            ampInHas: q('div:has(& p)'),                  // ''
        });
    })()"#;
    let v = boot_and_eval(&page_url(), expr).await;
    let o: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(
        o,
        serde_json::json!({
            "isNsForgiven": "", "isMixed": "d1", "isComplex": "p1", "isEmptyItem": "d1",
            "notNsThrows": "THROW SyntaxError", "whereNs": "d2",
            "ampMatches": true, "ampClosest": "p1", "ampInHas": ""
        })
    );
}

/// css-nesting in the shim CSSOM: nested rules are exposed via cssRules with
/// `&`-explicit selectorText, cascade through getComputedStyle via the
/// desugared selector, and support insertRule/deleteRule.
#[tokio::test]
async fn css_nesting_cssom_and_cascade() {
    let expr = r#"(() => {
        const st = document.createElement('style');
        st.textContent = '.a { color: red; .b { color: blue; } &.c { color: green; } > .d { color: yellow } }';
        document.head.appendChild(st);
        const r = st.sheet.cssRules[0];
        document.body.innerHTML = '<div class="a" id="na"><span class="b" id="nb"></span><span class="d" id="nd"></span></div>';
        const out = {
            sel: r.selectorText,
            n: r.cssRules.length,
            nested: [...r.cssRules].map(x => x.selectorText),
            ownColor: r.style.color,
            cssText: r.cssText,
            a: getComputedStyle(document.getElementById('na')).color,
            b: getComputedStyle(document.getElementById('nb')).color,
            d: getComputedStyle(document.getElementById('nd')).color,
            protoCssRules: 'cssRules' in CSSStyleRule.prototype,
        };
        // insertRule / deleteRule on the style rule (nested)
        const i = r.insertRule('.e { color: teal }', 0);
        out.inserted = { i, n: r.cssRules.length, sel: r.cssRules[0].selectorText, cssText: r.cssText };
        r.deleteRule(0);
        out.afterDelete = { n: r.cssRules.length, cssText: r.cssText };
        try { r.insertRule('::: { color: blue }', 0); out.badInsert = 'no-throw'; }
        catch (e) { out.badInsert = 'THROW ' + e.name; }
        return JSON.stringify(out);
    })()"#;
    let v = boot_and_eval(&page_url(), expr).await;
    let o: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(o["sel"], ".a");
    // A rule holding BOTH declarations and nested rules exposes the
    // declarations as a TRAILING CSSNestedDeclarations child (WPT
    // css/cssom/cssstyledeclaration-nested), so the count is 4, not 3.
    assert_eq!(o["n"], 4);
    // The trailing CSSNestedDeclarations has NO selectorText (the interface
    // only exposes style/cssText), so it maps to null here.
    assert_eq!(o["nested"], serde_json::json!(["& .b", "&.c", "& > .d", null]));
    assert_eq!(o["ownColor"], "red");
    assert_eq!(o["a"], "rgb(255, 0, 0)");
    assert_eq!(o["b"], "rgb(0, 0, 255)");
    assert_eq!(o["d"], "rgb(255, 255, 0)");
    assert_eq!(o["protoCssRules"], true);
    assert_eq!(o["inserted"]["n"], 5);
    assert_eq!(o["inserted"]["sel"], "& .e");
    assert_eq!(o["afterDelete"]["n"], 4);
    assert_eq!(o["badInsert"], "THROW SyntaxError");
    assert!(o["cssText"].as_str().unwrap().contains("& .b { color: blue; }"));
}

/// Deep nesting + parent-list desugar + nested @media grouping rule shape.
#[tokio::test]
async fn css_nesting_deep_and_list_parent() {
    let expr = r#"(() => {
        const st = document.createElement('style');
        st.textContent = '.a { .b { .c { color: navy } } } .p, .q { .r { color: olive } } .m { @media (min-width: 1px) { .b { color: fuchsia } } }';
        document.head.appendChild(st);
        const r0 = st.sheet.cssRules[0];
        const r1 = st.sheet.cssRules[1];
        const r2 = st.sheet.cssRules[2];
        return JSON.stringify({
            deep1: r0.cssRules[0].selectorText,          // '& .b'
            deep2: r0.cssRules[0].cssRules[0].selectorText, // '& .c'
            listSel: r1.cssRules[0].selectorText,        // '& .r'
            mediaCtor: r2.cssRules[0].constructor.name,  // CSSMediaRule
            mediaInner: r2.cssRules[0].cssRules[0].selectorText, // '& .b'
        });
    })()"#;
    let v = boot_and_eval(&page_url(), expr).await;
    let o: serde_json::Value = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert_eq!(
        o,
        serde_json::json!({
            "deep1": "& .b", "deep2": "& .c", "listSel": "& .r",
            "mediaCtor": "CSSMediaRule", "mediaInner": "& .b"
        })
    );
}
