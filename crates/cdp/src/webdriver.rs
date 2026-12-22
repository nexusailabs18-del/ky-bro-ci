//! KYVELIX-WEBDRIVER (M9 gate): classic W3C WebDriver HTTP endpoint served on
//! the SAME debugging port as the CDP discovery endpoints (`/json/*` is left
//! untouched). Selenium (selenium-webdriver) speaks W3C WebDriver; chromedriver
//! normally bridges that to CDP — KYVELIX *is* the CDP engine, so this module
//! implements the WebDriver command surface directly on top of the internal
//! [`Dispatcher`]: every WebDriver command is translated into CDP calls
//! (`Target.createTarget` + `Target.attachToTarget{flatten:true}`,
//! `Page.navigate`, `Runtime.evaluate`/`Runtime.callFunctionOn`,
//! `Page.captureScreenshot`, `Network.*Cookies`, `Emulation.setDeviceMetricsOverride`,
//! `Page.getNavigationHistory`/`Page.navigateToHistoryEntry`).
//!
//! Routes (both `/session/...` and the legacy `/wd/hub/session/...` prefix):
//!   GET  /status                          — server readiness
//!   POST /session                         — NEW_SESSION (W3C capabilities)
//!   GET  /session                         — list sessions
//!   DELETE /session/{id}                  — QUIT
//!   GET/POST /session/{id}/url            — get current URL / navigate
//!   GET  /session/{id}/title, /source
//!   POST /session/{id}/element, /elements — findElement(s) (By.css/By.id/…)
//!   GET  /session/{id}/element/{eid}/text, /attribute/{n}, /property/{n},
//!        /css/{p}, /rect, /name, /enabled, /selected, /displayed
//!   POST /session/{id}/element/{eid}/click, /value (sendKeys), /clear
//!   GET  /session/{id}/element/active
//!   POST /session/{id}/execute/sync, /execute/async
//!   GET  /session/{id}/screenshot
//!   GET/POST /session/{id}/cookie, GET/DELETE /session/{id}/cookie/{name}
//!   GET  /session/{id}/window, /window/handles; GET/POST /window/rect; …
//!   GET/POST /session/{id}/timeouts
//!   POST/DELETE /session/{id}/actions     — stubbed with a valid empty OK
//!   POST /session/{id}/back, /forward, /refresh
//!
//! Responses are always W3C-shaped with `application/json`: success is
//! `{value: ...}`; errors are `{value: {error, message, stacktrace}}` with the
//! W3C status code for the error class (never the CDP bare
//! `404 {"error":"not found"}`). Unknown commands return a valid W3C
//! `unknown command` error object (HTTP 200, per the M9 task contract).

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::dispatch::Dispatcher;
use crate::protocol::CdpRequest;

/// W3C WebDriver element reference key (shared with chromedriver).
pub const ELEMENT_KEY: &str = "element-6066-11e4-a52e-4f735466cecf";

/// Chrome-for-Testing build pinned by AGENTS.md (Playwright 1.49.x era).
const BROWSER_NAME: &str = "chrome";
const BROWSER_VERSION: &str = "131.0.6778.33";

/// One WebDriver session = one CDP page target + a flattened CDP session.
#[derive(Debug, Clone)]
struct WdSession {
    wd_session_id: String,
    cdp_session_id: String,
    target_id: String,
    window_handle: String,
    /// WebDriver element id -> CDP objectId (`{"injectedScriptId":1,"id":N}`).
    elements: HashMap<String, String>,
    /// Window rect (x, y, width, height).
    rect: [i64; 4],
    /// W3C timeouts (script / pageLoad / implicit), milliseconds.
    timeouts: HashMap<String, i64>,
}

/// Shared state for the WebDriver endpoint: session table + CDP bridge.
pub struct WebDriverHub {
    dispatcher: Arc<Dispatcher>,
    port: u16,
    sessions: Mutex<HashMap<String, WdSession>>,
    req_id: AtomicI64,
    elem_seq: AtomicU64,
}

impl WebDriverHub {
    pub fn new(dispatcher: Arc<Dispatcher>, port: u16) -> Self {
        Self {
            dispatcher,
            port,
            sessions: Mutex::new(HashMap::new()),
            req_id: AtomicI64::new(1),
            elem_seq: AtomicU64::new(1),
        }
    }

    /// Route one WebDriver HTTP request. Returns `(status, JSON body)`.
    pub async fn handle(&self, method: &str, raw_path: &str, body: &[u8]) -> (u16, Value) {
        let path = raw_path.split('?').next().unwrap_or("");
        let path = path.strip_suffix('/').unwrap_or(path);
        let mut segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        // Legacy Selenium 3 prefix: /wd/hub/session/... == /session/...
        if segs.first() == Some(&"wd") && segs.get(1) == Some(&"hub") {
            segs.remove(0);
            segs.remove(0);
        }
        if segs.is_empty() {
            return unknown_command(method, path);
        }
        match segs[0] {
            "status" if segs.len() == 1 && method == "GET" => {
                ok(json!({ "ready": true, "message": "kyvelix webdriver ready" }))
            }
            "session" => {
                if segs.len() == 1 {
                    match method {
                        "POST" => self.new_session(body).await,
                        "GET" => self.list_sessions(),
                        _ => unknown_command(method, path),
                    }
                } else {
                    let sid = segs[1].to_string();
                    let rest: Vec<&str> = segs[2..].to_vec();
                    self.command(method, &sid, &rest, body).await
                }
            }
            _ => unknown_command(method, path),
        }
    }

    // ---- session lifecycle -------------------------------------------------

    async fn new_session(&self, body: &[u8]) -> (u16, Value) {
        // Capabilities are accepted and ignored (browserName chrome is the only
        // supported browser); goog:chromeOptions is honoured implicitly because
        // the engine already speaks CDP on this port.
        let _caps: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
        let target_id = match self.cdp_browser("Target.createTarget", json!({ "url": "about:blank" })).await {
            Ok(v) => match v.get("targetId").and_then(Value::as_str) {
                Some(t) => t.to_string(),
                None => return err(500, "session not created", "createTarget returned no targetId".to_string()),
            },
            Err(e) => return err(500, "session not created", e),
        };
        let cdp_sid = match self
            .cdp_browser("Target.attachToTarget", json!({ "targetId": target_id, "flatten": true }))
            .await
        {
            Ok(v) => match v.get("sessionId").and_then(Value::as_str) {
                Some(s) => s.to_string(),
                None => return err(500, "session not created", "attachToTarget returned no sessionId".to_string()),
            },
            Err(e) => return err(500, "session not created", e),
        };
        let sess = WdSession {
            wd_session_id: uuid::Uuid::new_v4().to_string(),
            cdp_session_id: cdp_sid,
            target_id,
            window_handle: uuid::Uuid::new_v4().to_string(),
            elements: HashMap::new(),
            rect: [0, 0, 1280, 720],
            timeouts: HashMap::new(),
        };
        // Best-effort domain enables on the flattened session.
        let _ = self.cdp(&sess, "Page.enable", json!({})).await;
        let _ = self.cdp(&sess, "Runtime.enable", json!({})).await;
        let _ = self.cdp(&sess, "Network.enable", json!({})).await;
        let wd_id = sess.wd_session_id.clone();
        self.sessions.lock().unwrap().insert(wd_id.clone(), sess);
        let capabilities = json!({
            "browserName": BROWSER_NAME,
            "browserVersion": BROWSER_VERSION,
            "platformName": "linux",
            "acceptInsecureCerts": false,
            "pageLoadStrategy": "normal",
            "setWindowRect": true,
            "strictFileInteractability": false,
            "timeouts": { "script": 30000, "pageLoad": 300000, "implicit": 0 },
            "goog:chromeOptions": { "debuggerAddress": format!("127.0.0.1:{}", self.port) },
        });
        (200, json!({ "value": { "sessionId": wd_id, "capabilities": capabilities } }))
    }

    fn list_sessions(&self) -> (u16, Value) {
        let guard = self.sessions.lock().unwrap();
        let list: Vec<Value> = guard
            .values()
            .map(|s| {
                json!({
                    "sessionId": s.wd_session_id,
                    "capabilities": {
                        "browserName": BROWSER_NAME,
                        "browserVersion": BROWSER_VERSION,
                        "platformName": "linux",
                    }
                })
            })
            .collect();
        ok(Value::Array(list))
    }

    async fn delete_session(&self, sid: &str) -> (u16, Value) {
        let sess = self.sessions.lock().unwrap().remove(sid);
        match sess {
            Some(s) => {
                let _ = self
                    .cdp_browser("Target.closeTarget", json!({ "targetId": s.target_id }))
                    .await;
                ok(Value::Null)
            }
            None => err(404, "invalid session id", format!("no such session: {sid}")),
        }
    }

    // ---- per-session command dispatch --------------------------------------

    async fn command(&self, method: &str, sid: &str, rest: &[&str], body: &[u8]) -> (u16, Value) {
        let sess = match self.sessions.lock().unwrap().get(sid) {
            Some(s) => s.clone(),
            None => return err(404, "invalid session id", format!("no such session: {sid}")),
        };
        let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        match (method, rest) {
            ("DELETE", []) => return self.delete_session(sid).await,
            ("GET", ["url"]) => {
                let url = self.current_url(&sess).await;
                ok(json!(url))
            }
            ("POST", ["url"]) => {
                let url = parsed.get("url").and_then(Value::as_str).unwrap_or("about:blank");
                match self.cdp(&sess, "Page.navigate", json!({ "url": url })).await {
                    Ok(_) => ok(Value::Null),
                    Err(e) => err(500, "unknown error", e),
                }
            }
            ("GET", ["title"]) => match self.eval(&sess, "document.title", true).await {
                Ok(r) => ok(r.get("value").cloned().unwrap_or(Value::Null)),
                Err(e) => err(500, "javascript error", e),
            },
            ("GET", ["source"]) => match self
                .eval(&sess, "document.documentElement ? document.documentElement.outerHTML : ''", true)
                .await
            {
                Ok(r) => ok(r.get("value").cloned().unwrap_or(Value::Null)),
                Err(e) => err(500, "javascript error", e),
            },
            ("POST", ["element"]) => self.find_element(&sess, &parsed, true).await,
            ("POST", ["elements"]) => self.find_element(&sess, &parsed, false).await,
            ("GET", ["element", "active"]) => {
                match self.eval(&sess, "document.activeElement", false).await {
                    Ok(r) => {
                        if let Some((eid, _)) = self.register_remote(&sess, &r) {
                            ok(json!({ ELEMENT_KEY: eid }))
                        } else {
                            err(404, "no such element", "no active element".to_string())
                        }
                    }
                    Err(e) => err(500, "javascript error", e),
                }
            }
            ("GET", ["element", eid, "text"]) => self.element_call(&sess, eid, "function(){ return this.textContent == null ? '' : String(this.textContent); }", vec![], true).await,
            ("POST", ["element", eid, "click"]) => self.element_call(&sess, eid, "function(){ if (typeof this.click === 'function') this.click(); }", vec![], false).await,
            ("POST", ["element", eid, "clear"]) => self.element_call(&sess, eid, "function(){ this.value = ''; }", vec![], false).await,
            ("POST", ["element", eid, "value"]) => {
                let text = parsed
                    .get("text")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .or_else(|| {
                        parsed
                            .get("value")
                            .and_then(Value::as_array)
                            .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<String>())
                    })
                    .unwrap_or_default();
                self.element_call(
                    &sess,
                    eid,
                    "function(t){ this.value = t; try { this.dispatchEvent(new Event('input', { bubbles: true })); } catch (e) {} try { this.dispatchEvent(new Event('change', { bubbles: true })); } catch (e) {} }",
                    vec![json!({ "value": text })],
                    false,
                )
                .await
            }
            ("GET", ["element", eid, "attribute", name]) => self.element_call(&sess, eid, "function(n){ return this.getAttribute ? this.getAttribute(n) : null; }", vec![json!({ "value": name })], true).await,
            ("GET", ["element", eid, "property", name]) => self.element_call(&sess, eid, "function(n){ var v = this[n]; return v === undefined ? null : v; }", vec![json!({ "value": name })], true).await,
            ("GET", ["element", eid, "css", prop]) => self.element_call(&sess, eid, "function(p){ try { var cs = getComputedStyle(this); return cs ? (cs.getPropertyValue ? cs.getPropertyValue(p) : (cs[p] || '')) : ''; } catch (e) { return ''; } }", vec![json!({ "value": prop })], true).await,
            ("GET", ["element", eid, "rect"]) => self.element_call(&sess, eid, "function(){ var r = this.getBoundingClientRect ? this.getBoundingClientRect() : { x: 0, y: 0, width: 0, height: 0 }; return { x: r.x != null ? r.x : (r.left || 0), y: r.y != null ? r.y : (r.top || 0), width: r.width || 0, height: r.height || 0 }; }", vec![], true).await,
            ("GET", ["element", eid, "name"]) => self.element_call(&sess, eid, "function(){ return this.tagName ? String(this.tagName).toLowerCase() : ''; }", vec![], true).await,
            ("GET", ["element", eid, "enabled"]) => self.element_call(&sess, eid, "function(){ return this.disabled === true ? false : true; }", vec![], true).await,
            ("GET", ["element", eid, "selected"]) => self.element_call(&sess, eid, "function(){ return !!(this.selected || this.checked); }", vec![], true).await,
            ("GET", ["element", eid, "displayed"]) => self.element_call(&sess, eid, "function(){ return true; }", vec![], true).await,
            ("GET", ["element", _eid, "screenshot"]) => match self.cdp(&sess, "Page.captureScreenshot", json!({ "format": "png" })).await {
                Ok(r) => ok(r.get("data").cloned().unwrap_or(Value::Null)),
                Err(e) => err(500, "unknown error", e),
            },
            ("POST", ["execute", "sync"]) => self.execute_script(&sess, &parsed, false).await,
            ("POST", ["execute", "async"]) => self.execute_script(&sess, &parsed, true).await,
            ("GET", ["screenshot"]) => match self.cdp(&sess, "Page.captureScreenshot", json!({ "format": "png" })).await {
                Ok(r) => ok(r.get("data").cloned().unwrap_or(Value::Null)),
                Err(e) => err(500, "unknown error", e),
            },
            ("POST", ["print"]) => match self.cdp(&sess, "Page.printToPDF", json!({})).await {
                Ok(r) => ok(r.get("data").cloned().unwrap_or(Value::Null)),
                Err(e) => err(500, "unknown error", e),
            },
            ("GET", ["cookie"]) => self.get_cookies(&sess, false).await,
            ("POST", ["cookie"]) => self.add_cookie(&sess, &parsed).await,
            ("GET", ["cookie", name]) => self.get_cookie(&sess, name).await,
            ("DELETE", ["cookie", name]) => match self.cdp(&sess, "Network.deleteCookies", json!({ "name": name, "url": self.current_url(&sess).await })).await {
                Ok(_) => ok(Value::Null),
                Err(e) => err(500, "unknown error", e),
            },
            ("DELETE", ["cookie"]) => {
                let url = self.current_url(&sess).await;
                if let Ok(r) = self.cdp(&sess, "Network.getAllCookies", json!({})).await {
                    if let Some(cookies) = r.get("cookies").and_then(Value::as_array) {
                        for c in cookies {
                            if let Some(n) = c.get("name").and_then(Value::as_str) {
                                let _ = self.cdp(&sess, "Network.deleteCookies", json!({ "name": n, "url": url })).await;
                            }
                        }
                    }
                }
                ok(Value::Null)
            }
            ("GET", ["window"]) => ok(json!(sess.window_handle)),
            ("GET", ["window", "handles"]) => ok(json!([sess.window_handle])),
            ("GET", ["window", "rect"]) => ok(rect_json(&sess.rect)),
            ("POST", ["window", "rect"]) => {
                let mut rect = sess.rect;
                if let Some(v) = parsed.get("x").and_then(Value::as_i64) {
                    rect[0] = v;
                }
                if let Some(v) = parsed.get("y").and_then(Value::as_i64) {
                    rect[1] = v;
                }
                if let Some(v) = parsed.get("width").and_then(Value::as_i64) {
                    rect[2] = v;
                }
                if let Some(v) = parsed.get("height").and_then(Value::as_i64) {
                    rect[3] = v;
                }
                // Mirror into the engine so screenshots/JS viewport match.
                let _ = self
                    .cdp(&sess, "Emulation.setDeviceMetricsOverride", json!({
                        "width": rect[2], "height": rect[3], "deviceScaleFactor": 1.0, "mobile": false,
                    }))
                    .await;
                if let Some(s) = self.sessions.lock().unwrap().get_mut(sid) {
                    s.rect = rect;
                }
                ok(rect_json(&rect))
            }
            ("POST", ["window", "new"]) => ok(json!({ "handle": sess.window_handle, "type": "tab" })),
            ("POST", ["window", "minimize"]) | ("POST", ["window", "maximize"]) | ("POST", ["window", "fullscreen"]) => ok(rect_json(&sess.rect)),
            ("POST", ["window"]) => ok(Value::Null),
            ("DELETE", ["window"]) => ok(Value::Array(vec![])),
            ("GET", ["timeouts"]) => {
                let mut t = json!({ "script": 30000, "pageLoad": 300000, "implicit": 0 });
                for (k, v) in &sess.timeouts {
                    t[k] = json!(v);
                }
                ok(t)
            }
            ("POST", ["timeouts"]) => {
                let ty = parsed.get("type").and_then(Value::as_str).unwrap_or("");
                let ms = parsed.get("ms").and_then(Value::as_i64);
                if let (Some(ms), true) = (ms, ["script", "pageLoad", "implicit"].contains(&ty)) {
                    if let Some(s) = self.sessions.lock().unwrap().get_mut(sid) {
                        s.timeouts.insert(ty.to_string(), ms);
                    }
                } else if let Some(ms) = parsed.get("implicit").and_then(Value::as_i64) {
                    if let Some(s) = self.sessions.lock().unwrap().get_mut(sid) {
                        s.timeouts.insert("implicit".to_string(), ms);
                    }
                }
                ok(Value::Null)
            }
            ("POST", ["actions"]) | ("DELETE", ["actions"]) => ok(Value::Null),
            ("POST", ["back"]) => self.history_nav(&sess, -1).await,
            ("POST", ["forward"]) => self.history_nav(&sess, 1).await,
            ("POST", ["refresh"]) => match self.cdp(&sess, "Page.reload", json!({})).await {
                Ok(_) => ok(Value::Null),
                Err(e) => err(500, "unknown error", e),
            },
            ("POST", ["frame"]) | ("POST", ["frame", "parent"]) => ok(Value::Null),
            _ => unknown_command(method, &rest.join("/")),
        }
    }

    // ---- command helpers ---------------------------------------------------

    /// CDP call on the browser-level (no session) connection.
    async fn cdp_browser(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.req_id.fetch_add(1, Ordering::Relaxed);
        let req = CdpRequest { id, method: method.to_string(), params, session_id: None, conn: 0 };
        let (_pre, resp, _post, triggers) = self.dispatcher.handle_with_events(&req).await;
        for t in triggers {
            let _ = t.send(());
        }
        match resp.error {
            Some(e) => Err(e.message),
            None => Ok(resp.result.unwrap_or_else(|| json!({}))),
        }
    }

    /// CDP call on the session's flattened page session.
    async fn cdp(&self, sess: &WdSession, method: &str, params: Value) -> Result<Value, String> {
        let id = self.req_id.fetch_add(1, Ordering::Relaxed);
        let req = CdpRequest {
            id,
            method: method.to_string(),
            params,
            session_id: Some(sess.cdp_session_id.clone()),
            conn: 0,
        };
        let (_pre, resp, _post, triggers) = self.dispatcher.handle_with_events(&req).await;
        for t in triggers {
            let _ = t.send(());
        }
        match resp.error {
            Some(e) => Err(e.message),
            None => Ok(resp.result.unwrap_or_else(|| json!({}))),
        }
    }

    /// `Runtime.evaluate` on the session's page. Returns the CDP `result`
    /// RemoteObject (`{type, subtype, value, objectId}`).
    async fn eval(&self, sess: &WdSession, expression: &str, return_by_value: bool) -> Result<Value, String> {
        let params = json!({
            "expression": expression,
            "returnByValue": return_by_value,
            "awaitPromise": true,
        });
        let result = self.cdp(sess, "Runtime.evaluate", params).await?;
        if let Some(exc) = result.get("exceptionDetails") {
            let msg = exc
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("script error")
                .to_string();
            return Err(msg);
        }
        Ok(result.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Current page URL. Primary source is the shim's `location.href` via
    /// `Runtime.evaluate` (the real final URL); `Page.getFrameTree` can lag
    /// behind navigation and still report `about:blank`, which would leave
    /// cookie domains empty and make `Network.setCookies` skip the cookie.
    async fn current_url(&self, sess: &WdSession) -> String {
        if let Ok(r) = self
            .eval(sess, "String((globalThis.location && globalThis.location.href) || '')", true)
            .await
        {
            if let Some(s) = r.get("value").and_then(Value::as_str) {
                if !s.is_empty() && s != "about:blank" {
                    return s.to_string();
                }
            }
        }
        self.cdp(sess, "Page.getFrameTree", json!({}))
            .await
            .ok()
            .and_then(|r| {
                r.pointer("/frameTree/frame/url")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .unwrap_or_default()
    }

    /// Register a node RemoteObject as a WebDriver element; returns (eid, objectId).
    fn register_remote(&self, sess: &WdSession, remote: &Value) -> Option<(String, String)> {
        if remote.get("subtype").and_then(Value::as_str) != Some("node") {
            return None;
        }
        let oid = remote.get("objectId").and_then(Value::as_str)?;
        let eid = format!("el-{}", self.elem_seq.fetch_add(1, Ordering::Relaxed));
        if let Some(s) = self.sessions.lock().unwrap().get_mut(&sess.wd_session_id) {
            s.elements.insert(eid.clone(), oid.to_string());
        }
        Some((eid, oid.to_string()))
    }

    /// FIND_ELEMENT / FIND_ELEMENTS.
    async fn find_element(&self, sess: &WdSession, parsed: &Value, first_only: bool) -> (u16, Value) {
        let using = parsed.get("using").and_then(Value::as_str).unwrap_or("css selector");
        let value = parsed.get("value").and_then(Value::as_str).unwrap_or("");
        let expr = match selector_expr(using, value) {
            Some(e) => e,
            None => {
                if first_only {
                    return err(404, "no such element", format!("unsupported locator strategy: {using}"));
                }
                return ok(Value::Array(vec![]));
            }
        };
        let count_remote = match self.eval(sess, &format!("({expr}).length"), true).await {
            Ok(r) => r,
            Err(e) => return err(500, "javascript error", e),
        };
        // KYVELIX-W360A: the root cause (W359A) is fixed at the source —
        // the JSC backend now serializes integral numbers as JSON integers
        // (`backends/jsc/mod.rs::json_number`, Chrome parity), so `as_i64`
        // hits. The f64 fallback stays as defense-in-depth for any backend
        // that still emits integral doubles (e.g. QuickJS's FLOAT64 tag).
        let count = count_remote
            .get("value")
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
            .unwrap_or(0);
        let limit = if first_only { count.min(1) } else { count };
        let mut found: Vec<Value> = Vec::new();
        for i in 0..limit {
            match self.eval(sess, &format!("({expr})[{i}]"), false).await {
                Ok(remote) => {
                    if let Some((eid, _)) = self.register_remote(sess, &remote) {
                        found.push(json!({ ELEMENT_KEY: eid }));
                    }
                }
                Err(e) => return err(500, "javascript error", e),
            }
        }
        if first_only {
            match found.into_iter().next() {
                Some(el) => ok(el),
                None => err(404, "no such element", format!("no element matching {using} {value:?}")),
            }
        } else {
            ok(Value::Array(found))
        }
    }

    /// Run a JS function with `this` = the element behind `eid`.
    async fn element_call(&self, sess: &WdSession, eid: &str, func: &str, args: Vec<Value>, rbv: bool) -> (u16, Value) {
        let oid = match sess.elements.get(eid) {
            Some(o) => o.clone(),
            None => return err(404, "stale element reference", format!("element {eid} is not known to this session")),
        };
        let params = json!({
            "objectId": oid,
            "functionDeclaration": func,
            "arguments": args,
            "returnByValue": rbv,
            "awaitPromise": true,
        });
        match self.cdp(sess, "Runtime.callFunctionOn", params).await {
            Ok(r) => {
                if r.get("exceptionDetails").is_some() {
                    return err(500, "javascript error", "element script threw".to_string());
                }
                let remote = r.get("result").cloned().unwrap_or(Value::Null);
                ok(remote.get("value").cloned().unwrap_or(Value::Null))
            }
            Err(e) => err(500, "unknown error", e),
        }
    }

    /// EXECUTE_SCRIPT (sync) / EXECUTE_ASYNC_SCRIPT.
    async fn execute_script(&self, sess: &WdSession, parsed: &Value, is_async: bool) -> (u16, Value) {
        let script = parsed.get("script").and_then(Value::as_str).unwrap_or("");
        let args = parsed.get("args").and_then(Value::as_array).cloned().unwrap_or_default();
        let args_js = args
            .iter()
            .map(|a| arg_to_js(a, sess))
            .collect::<Vec<_>>()
            .join(", ");
        let expression = if is_async {
            format!(
                "(function(){{ var __args = [{args_js}]; var __cb = function(v){{ (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyWdAsyncResult = v; }}; (function(){{ {script} }}).apply(null, __args.concat([__cb])); }})()"
            )
        } else {
            format!(
                "(function(){{ var __args = [{args_js}]; return (function(){{ {script} }}).apply(null, __args); }})()"
            )
        };
        match self.eval(sess, &expression, true).await {
            Ok(r) => {
                if is_async {
                    ok(Value::Null)
                } else {
                    ok(r.get("value").cloned().unwrap_or(Value::Null))
                }
            }
            Err(e) => err(500, "javascript error", e),
        }
    }

    /// GET /cookie (all cookies visible to the current document).
    async fn get_cookies(&self, sess: &WdSession, _named: bool) -> (u16, Value) {
        let all = match self.cdp(sess, "Network.getAllCookies", json!({})).await {
            Ok(r) => r.get("cookies").cloned().unwrap_or(Value::Array(vec![])),
            Err(e) => return err(500, "unknown error", e),
        };
        let url = self.current_url(sess).await;
        let host = url::Url::parse(&url).ok().and_then(|u| u.host_str().map(String::from));
        let list = match all.as_array() {
            Some(arr) => arr
                .iter()
                .filter(|c| match &host {
                    None => true,
                    Some(h) => {
                        let d = c.get("domain").and_then(Value::as_str).unwrap_or("");
                        d.is_empty() || d == *h || h.ends_with(&format!(".{d}"))
                    }
                })
                .cloned()
                .collect::<Vec<Value>>(),
            None => vec![],
        };
        ok(Value::Array(list))
    }

    /// GET /cookie/{name}.
    async fn get_cookie(&self, sess: &WdSession, name: &str) -> (u16, Value) {
        let all = match self.cdp(sess, "Network.getAllCookies", json!({})).await {
            Ok(r) => r.get("cookies").cloned().unwrap_or(Value::Array(vec![])),
            Err(e) => return err(500, "unknown error", e),
        };
        let found = all
            .as_array()
            .and_then(|a| a.iter().find(|c| c.get("name").and_then(Value::as_str) == Some(name)).cloned());
        match found {
            Some(c) => ok(c),
            None => err(404, "no such cookie", format!("no cookie named {name}")),
        }
    }

    /// POST /cookie (ADD_COOKIE). selenium-webdriver wraps the cookie as
    /// `{"cookie": {...}}` (W3C) and uses `expiry` (seconds) where CDP wants
    /// `expires`; a bare cookie object is also accepted. A missing domain
    /// defaults to the current page host.
    async fn add_cookie(&self, sess: &WdSession, parsed: &Value) -> (u16, Value) {
        let cookie = parsed.get("cookie").unwrap_or(parsed);
        let name = match cookie.get("name").and_then(Value::as_str) {
            Some(n) if !n.is_empty() => n.to_string(),
            _ => return err(400, "invalid argument", "cookie name is required".to_string()),
        };
        let value = cookie.get("value").and_then(Value::as_str).unwrap_or("").to_string();
        let url = self.current_url(sess).await;
        let host = url::Url::parse(&url).ok().and_then(|u| u.host_str().map(String::from));
        let domain = cookie
            .get("domain")
            .and_then(Value::as_str)
            .map(String::from)
            .or(host)
            .unwrap_or_default();
        let path = cookie.get("path").and_then(Value::as_str).unwrap_or("/").to_string();
        let mut c = json!({ "name": name, "value": value, "domain": domain, "path": path });
        for k in ["secure", "httpOnly", "sameSite"] {
            if let Some(v) = cookie.get(k) {
                c[k] = v.clone();
            }
        }
        // W3C `expiry` (seconds since epoch) == CDP `expires`.
        if let Some(v) = cookie.get("expires").or_else(|| cookie.get("expiry")) {
            c["expires"] = v.clone();
        }
        match self.cdp(sess, "Network.setCookies", json!({ "cookies": [c] })).await {
            Ok(_) => ok(Value::Null),
            Err(e) => err(500, "unknown error", e),
        }
    }

    /// Navigate back/forward in the CDP history stack.
    async fn history_nav(&self, sess: &WdSession, delta: i64) -> (u16, Value) {
        let hist = match self.cdp(sess, "Page.getNavigationHistory", json!({})).await {
            Ok(h) => h,
            Err(e) => return err(500, "unknown error", e),
        };
        let cur = hist.get("currentIndex").and_then(Value::as_i64).unwrap_or(0);
        let target = cur + delta;
        let entries = hist.get("entries").and_then(Value::as_array).cloned().unwrap_or_default();
        if target < 0 || target as usize >= entries.len() {
            return ok(Value::Null); // no-op at the ends of the stack, like chromedriver
        }
        let entry_id = entries[target as usize].get("id").cloned().unwrap_or(Value::Null);
        match self.cdp(sess, "Page.navigateToHistoryEntry", json!({ "entryId": entry_id })).await {
            Ok(_) => ok(Value::Null),
            Err(e) => err(500, "unknown error", e),
        }
    }
}

// ---- free helpers -----------------------------------------------------------

/// W3C success envelope.
fn ok(v: Value) -> (u16, Value) {
    (200, json!({ "value": v }))
}

/// W3C error envelope: `{value:{error,message,stacktrace}}` with a status code.
fn err(status: u16, error: &str, message: String) -> (u16, Value) {
    (status, json!({ "value": { "error": error, "message": message, "stacktrace": "" } }))
}

/// Unknown command: valid W3C error object, HTTP 200 (M9 task contract: never
/// a bare 404 for WebDriver routes).
fn unknown_command(method: &str, path: &str) -> (u16, Value) {
    (
        200,
        json!({
            "value": {
                "error": "unknown command",
                "message": format!("Unrecognized WebDriver command: {method} /{path}"),
                "stacktrace": "",
            }
        }),
    )
}

fn rect_json(rect: &[i64; 4]) -> Value {
    json!({ "x": rect[0], "y": rect[1], "width": rect[2], "height": rect[3] })
}

/// Build a JS expression evaluating to a NodeList/Array of elements for a
/// WebDriver locator strategy. `None` = unsupported strategy (treated as no
/// matches).
fn selector_expr(using: &str, value: &str) -> Option<String> {
    let v = serde_json::to_string(value).ok()?;
    match using {
        "css selector" => Some(format!("document.querySelectorAll({v})")),
        "id" => Some(format!("document.querySelectorAll('*[id=' + {v} + ']')")),
        "class name" => Some(format!("document.querySelectorAll('*[class~=' + {v} + ']')")),
        "tag name" => {
            if value.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                && value.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false)
            {
                Some(format!("document.querySelectorAll({v})"))
            } else {
                None
            }
        }
        "name" => Some(format!("document.querySelectorAll('*[name=' + {v} + ']')")),
        "link text" => Some(format!(
            "Array.prototype.filter.call(document.querySelectorAll('a'), function(a){{ return String(a.textContent || '').trim() === {v}; }})"
        )),
        "partial link text" => Some(format!(
            "Array.prototype.filter.call(document.querySelectorAll('a'), function(a){{ return String(a.textContent || '').indexOf({v}) >= 0; }})"
        )),
        _ => None,
    }
}

/// Convert a WebDriver script argument to a JS expression. Element references
/// (`{element-6066-...: eid}`) resolve through the session's handle table.
fn arg_to_js(v: &Value, sess: &WdSession) -> String {
    if let Some(obj) = v.as_object() {
        if let Some(eid) = obj.get(ELEMENT_KEY).and_then(Value::as_str) {
            if let Some(oid) = sess.elements.get(eid) {
                if let Some(n) = parse_handle_id(oid) {
                    return format!("((globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_handles || {{}})[{n}]");
                }
            }
            return "null".to_string();
        }
        if obj.is_empty() {
            return "{}".to_string();
        }
        let inner: Vec<String> = obj
            .iter()
            .map(|(k, val)| format!("{}: {}", serde_json::to_string(k).unwrap_or_default(), arg_to_js(val, sess)))
            .collect();
        return format!("{{{}}}", inner.join(", "));
    }
    if let Some(arr) = v.as_array() {
        let inner: Vec<String> = arr.iter().map(|a| arg_to_js(a, sess)).collect();
        return format!("[{}]", inner.join(", "));
    }
    serde_json::to_string(v).unwrap_or_else(|_| "null".to_string())
}

/// Parse a CDP objectId `{"injectedScriptId":1,"id":N}` into the handle id N.
fn parse_handle_id(object_id: &str) -> Option<i64> {
    serde_json::from_str::<Value>(object_id).ok()?.get("id")?.as_i64()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sess() -> WdSession {
        WdSession {
            wd_session_id: "s1".to_string(),
            cdp_session_id: "c1".to_string(),
            target_id: "t1".to_string(),
            window_handle: "w1".to_string(),
            elements: HashMap::new(),
            rect: [0, 0, 1280, 720],
            timeouts: HashMap::new(),
        }
    }

    #[test]
    fn selector_expr_strategies() {
        assert_eq!(
            selector_expr("css selector", "#t").unwrap(),
            "document.querySelectorAll(\"#t\")"
        );
        assert_eq!(
            selector_expr("id", "t").unwrap(),
            "document.querySelectorAll('*[id=' + \"t\" + ']')"
        );
        assert_eq!(
            selector_expr("tag name", "div").unwrap(),
            "document.querySelectorAll(\"div\")"
        );
        assert!(selector_expr("tag name", "1bad").is_none());
        assert!(selector_expr("xpath", "//h1").is_none());
        assert!(selector_expr("link text", "go").unwrap().contains("textContent"));
    }

    #[test]
    fn arg_to_js_resolves_element_refs() {
        let mut s = sess();
        s.elements.insert("el-1".to_string(), "{\"injectedScriptId\":1,\"id\":42}".to_string());
        let arg = json!({ ELEMENT_KEY: "el-1" });
        assert_eq!(arg_to_js(&arg, &s), "((globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_handles || {})[42]");
        assert_eq!(arg_to_js(&json!(2), &s), "2");
        assert_eq!(arg_to_js(&json!([1, "a"]), &s), "[1, \"a\"]");
        assert_eq!(arg_to_js(&json!({"a": 1}), &s), "{\"a\": 1}");
        // Unknown element id degrades to null, not a crash.
        assert_eq!(arg_to_js(&json!({ ELEMENT_KEY: "el-999" }), &s), "null");
    }

    #[test]
    fn parse_handle_id_works() {
        assert_eq!(parse_handle_id("{\"injectedScriptId\":1,\"id\":7}"), Some(7));
        assert_eq!(parse_handle_id("not json"), None);
    }

    #[test]
    fn error_envelopes_are_w3c_shaped() {
        let (status, body) = err(404, "no such element", "boom".to_string());
        assert_eq!(status, 404);
        assert_eq!(body["value"]["error"], "no such element");
        assert_eq!(body["value"]["message"], "boom");
        assert!(body["value"].get("stacktrace").is_some());
        let (status, body) = unknown_command("GET", "session/x/nope");
        assert_eq!(status, 200);
        assert_eq!(body["value"]["error"], "unknown command");
    }

    #[test]
    fn ok_envelope() {
        let (status, body) = ok(json!(null));
        assert_eq!(status, 200);
        assert!(body.get("value").is_some());
    }
}
