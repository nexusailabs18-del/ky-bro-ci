//! CDP Network/Fetch/Input domain dispatch (M4).
//!
//! Self-contained module implementing dispatch for Network, Fetch, and Input domains.
//! Returns (result, notifications) so the main dispatcher can call it with one match arm.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};

use kyvelix_fp::persona::Persona;
use kyvelix_net::{cdp_types, cookies::CookieJar};

/// A stored response body for `Network.getResponseBody`.
#[derive(Debug, Clone)]
pub struct StoredBody {
    pub data: Vec<u8>,
    /// True when the body is textual (send as UTF-8 string, not base64).
    pub is_text: bool,
}

/// Per-target network state.
#[derive(Debug)]
pub struct NetState {
    pub network_enabled: bool,
    pub fetch_enabled: bool,
    pub cache_disabled: bool,
    pub cookie_jar: CookieJar,
    pub input_log: Vec<Value>,
    /// Response bodies by requestId (for `Network.getResponseBody`).
    pub response_bodies: std::collections::HashMap<String, StoredBody>,
    /// KYVELIX-M4-NETREPORT: shared with the target's `NetReporter` so the
    /// JS fetch host fns only emit `Network.*` subresource events once the
    /// client has called `Network.enable` (Chrome emits nothing before it).
    /// A clone of this exact `Arc` is handed to the reporter at runtime
    /// creation, so flipping it here is observed everywhere.
    pub network_report_enabled: Arc<AtomicBool>,
    /// Shared with the target's `NetReporter`: true while Fetch interception
    /// is enabled, so subresource requests get a Chrome-parity
    /// `Fetch.requestPaused` (see `NetReporter::report_subresource`).
    pub fetch_report_enabled: Arc<AtomicBool>,
}

impl Default for NetState {
    fn default() -> Self {
        Self {
            network_enabled: false,
            fetch_enabled: false,
            cache_disabled: false,
            cookie_jar: CookieJar::default(),
            input_log: Vec::new(),
            response_bodies: std::collections::HashMap::new(),
            network_report_enabled: Arc::new(AtomicBool::new(false)),
            fetch_report_enabled: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl NetState {
    pub fn new() -> Self {
        Self::default()
    }
}

/// KYVELIX-W69: bound for the per-target input log. It grew by one entry
/// per Input.* event for the life of the target (a scraping session sends
/// many); the log is diagnostic-only, so keep the most recent entries.
const INPUT_LOG_MAX: usize = 1024;

fn push_input_log(state: &mut NetState, entry: Value) {
    state.input_log.push(entry);
    if state.input_log.len() > INPUT_LOG_MAX {
        let drop = state.input_log.len() - INPUT_LOG_MAX;
        state.input_log.drain(..drop);
    }
}

/// Dispatch a Network/Fetch/Input method.
/// Returns (result_json, notifications_to_emit).
pub async fn dispatch(
    method: &str,
    params: &Value,
    state: &mut NetState,
) -> Option<(Value, Vec<Value>)> {
    match method {
        // ---- Network domain ----
        "Network.enable" => {
            state.network_enabled = true;
            // KYVELIX-M4-NETREPORT: arm subresource reporting (shared Arc with
            // the target's NetReporter).
            state.network_report_enabled.store(true, Ordering::Relaxed);
            Some((json!({}), vec![]))
        }
        "Network.disable" => {
            state.network_enabled = false;
            state.network_report_enabled.store(false, Ordering::Relaxed);
            Some((json!({}), vec![]))
        }
        "Network.getCookies" => {
            let urls = params
                .get("urls")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();

            let mut cookies = Vec::new();
            for url_str in urls {
                if let Ok(url) = url::Url::parse(url_str) {
                    if let Some(header) = state.cookie_jar.header_for(&url) {
                        for pair in header.split("; ") {
                            if let Some((name, value)) = pair.split_once('=') {
                                cookies.push(json!({
                                    "name": name,
                                    "value": value,
                                    "domain": url.host_str().unwrap_or(""),
                                    "path": "/",
                                    "secure": url.scheme() == "https",
                                    "httpOnly": false,
                                    "session": true,
                                    "sameSite": "Lax",
                                }));
                            }
                        }
                    }
                }
            }
            Some((json!({ "cookies": cookies }), vec![]))
        }
        "Network.setCookies" => {
            let empty = vec![];
            let cookies = params
                .get("cookies")
                .and_then(|v| v.as_array())
                .unwrap_or(&empty);

            for cookie in cookies {
                let name = cookie.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let value = cookie.get("value").and_then(|v| v.as_str()).unwrap_or("");
                let domain = cookie.get("domain").and_then(|v| v.as_str()).unwrap_or("");
                let path = cookie.get("path").and_then(|v| v.as_str()).unwrap_or("/");
                let secure = cookie.get("secure").and_then(|v| v.as_bool()).unwrap_or(false);
                let http_only = cookie.get("httpOnly").and_then(|v| v.as_bool()).unwrap_or(false);
                let same_site = cookie.get("sameSite").and_then(|v| v.as_str()).unwrap_or("Lax");
                let expires = cookie.get("expires").and_then(|v| v.as_f64());

                if name.is_empty() || domain.is_empty() {
                    continue;
                }

                let mut set_cookie = format!("{}={}; Domain={}; Path={}", name, value, domain, path);
                if secure {
                    set_cookie.push_str("; Secure");
                }
                if http_only {
                    set_cookie.push_str("; HttpOnly");
                }
                // KYVELIX-WKA125 P1-20: only a REAL absolute expiry becomes an
                // `Expires=` attribute. Chromium's wire convention is `-1` for a
                // session cookie, and `0`/negative must never be turned into a
                // 1969 date (the jar would drop the cookie as already expired,
                // and the pre-epoch SystemTime add can panic) — no attribute =
                // session cookie, which is the correct meaning.
                if let Some(exp) = expires.filter(|e| *e >= 1.0) {
                    set_cookie.push_str(&format!("; Expires={}", httpdate::fmt_http_date(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs_f64(exp))));
                }
                set_cookie.push_str(&format!("; SameSite={}", same_site));

                if let Ok(url) = url::Url::parse(&format!("http{}://{}{}", if secure { "s" } else { "" }, domain, path)) {
                    state.cookie_jar.set_from_header(&url, &set_cookie);
                }
            }
            Some((json!({}), vec![]))
        }
        "Network.setCacheDisabled" => {
            state.cache_disabled = params
                .get("cacheDisabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Some((json!({}), vec![]))
        }
        "Network.getResponseBody" => {
            let request_id = params.get("requestId").and_then(|v| v.as_str()).unwrap_or("");
            match state.response_bodies.get(request_id) {
                Some(body) => {
                    let (data, b64) = if body.is_text {
                        (String::from_utf8_lossy(&body.data).into_owned(), false)
                    } else {
                        (kyvelix_net::proxy::base64_encode(&body.data), true)
                    };
                    Some((json!({ "body": data, "base64Encoded": b64 }), vec![]))
                }
                None => Some((
                    json!({ "error": { "code": -32602, "message": "No resource with given identifier found" } }),
                    vec![],
                )),
            }
        }
        "Network.deleteCookies" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let domain = params.get("domain").and_then(|v| v.as_str());
            let url = params
                .get("url")
                .and_then(|v| v.as_str())
                .and_then(|u| url::Url::parse(u).ok());
            state.cookie_jar.delete_matching(name, domain, url.as_ref());
            Some((json!({}), vec![]))
        }
        "Network.getAllCookies" => {
            let cookies: Vec<Value> = state
                .cookie_jar
                .iter()
                .map(|c| {
                    json!({
                        "name": c.name,
                        "value": c.value,
                        "domain": c.domain,
                        "path": c.path,
                        "secure": c.secure,
                        "httpOnly": c.http_only,
                        // KYVELIX-WKA125 P1-20: export the ABSOLUTE expiry (epoch
                        // seconds) so `Network.setCookies` can rebuild the same
                        // `Expires=` and a persistent cookie survives a restart.
                        // `null` = session cookie (no expiry), which is exactly
                        // what `setCookies`' `as_f64()` reads back as "no
                        // Expires attribute".
                        "expires": c.expires,
                        "session": c.expires.is_none(),
                        "sameSite": match c.same_site {
                            Some(kyvelix_net::cookies::SameSite::Lax) => "Lax",
                            Some(kyvelix_net::cookies::SameSite::Strict) => "Strict",
                            Some(kyvelix_net::cookies::SameSite::None) => "None",
                            None => "Lax",
                        },
                    })
                })
                .collect();
            Some((json!({ "cookies": cookies }), vec![]))
        }

        // ---- Fetch domain ----
        "Fetch.enable" => {
            state.fetch_enabled = true;
            // Arm subresource request-pausing (shared Arc with the reporter).
            state.fetch_report_enabled.store(true, Ordering::Relaxed);
            Some((json!({}), vec![]))
        }
        "Fetch.disable" => {
            state.fetch_enabled = false;
            state.fetch_report_enabled.store(false, Ordering::Relaxed);
            Some((json!({}), vec![]))
        }

        // ---- Input domain ----
        "Input.dispatchMouseEvent" => {
            let event_type = params.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let valid_types = ["mousePressed", "mouseReleased", "mouseMoved", "mouseWheel"];
            if !valid_types.contains(&event_type) {
                return Some((
                    json!({ "error": { "code": -32602, "message": "Invalid mouse event type" } }),
                    vec![],
                ));
            }
            push_input_log(state, json!({
                "domain": "Input",
                "method": "dispatchMouseEvent",
                "params": params,
            }));
            Some((json!({}), vec![]))
        }
        "Input.dispatchKeyEvent" => {
            let event_type = params.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let valid_types = ["keyDown", "keyUp", "rawKeyDown", "char"];
            if !valid_types.contains(&event_type) {
                return Some((
                    json!({ "error": { "code": -32602, "message": "Invalid key event type" } }),
                    vec![],
                ));
            }
            push_input_log(state, json!({
                "domain": "Input",
                "method": "dispatchKeyEvent",
                "params": params,
            }));
            Some((json!({}), vec![]))
        }
        "Input.insertText" => {
            let text = params.get("text").and_then(|v| v.as_str()).unwrap_or("");
            push_input_log(state, json!({
                "domain": "Input",
                "method": "insertText",
                "params": { "text": text },
            }));
            Some((json!({}), vec![]))
        }

        _ => None,
    }
}

/// Build a `Network.requestWillBeSent` notification.
pub fn build_request_will_be_sent(
    request_id: &str,
    loader_id: &str,
    document_url: &str,
    request: &cdp_types::CdpRequest,
    timestamp: cdp_types::Timestamp,
    wall_time: cdp_types::Timestamp,
    redirect_response: Option<&cdp_types::CdpResponse>,
) -> Value {
    let mut obj = json!({
        "requestId": request_id,
        "loaderId": loader_id,
        "documentURL": document_url,
        "request": request,
        "timestamp": timestamp,
        "wallTime": wall_time,
    });
    if let Some(resp) = redirect_response {
        obj["redirectResponse"] = json!(resp);
    }
    json!({
        "method": "Network.requestWillBeSent",
        "params": obj,
    })
}

/// Build a `Network.responseReceived` notification.
pub fn build_response_received(
    request_id: &str,
    loader_id: &str,
    timestamp: cdp_types::Timestamp,
    resource_type: &str,
    response: &cdp_types::CdpResponse,
) -> Value {
    json!({
        "method": "Network.responseReceived",
        "params": {
            "requestId": request_id,
            "loaderId": loader_id,
            "timestamp": timestamp,
            "type": resource_type,
            "response": response,
        },
    })
}

/// Build a `Network.loadingFinished` notification.
pub fn build_loading_finished(
    request_id: &str,
    timestamp: cdp_types::Timestamp,
    encoded_data_length: i64,
) -> Value {
    json!({
        "method": "Network.loadingFinished",
        "params": {
            "requestId": request_id,
            "timestamp": timestamp,
            "encodedDataLength": encoded_data_length,
        },
    })
}

/// Build a `Network.loadingFailed` notification.
pub fn build_loading_failed(
    request_id: &str,
    timestamp: cdp_types::Timestamp,
    resource_type: &str,
    error_text: &str,
    canceled: Option<bool>,
) -> Value {
    let mut params = json!({
        "requestId": request_id,
        "timestamp": timestamp,
        "type": resource_type,
        "errorText": error_text,
    });
    if let Some(c) = canceled {
        params["canceled"] = json!(c);
    }
    json!({
        "method": "Network.loadingFailed",
        "params": params,
    })
}

// ===========================================================================
// KYVELIX-M4-NETREPORT — Chrome-131-parity Network event construction.
//
// Wave 30 captured 249 divergences vs Chrome-for-Testing 131; the P0=43 root
// cause was a REPORTING gap (the engine fetched subresources fine but never
// told the CDP Network domain). This section builds the REAL Chrome-shaped
// events — requestWillBeSent(+ExtraInfo), responseReceived(+ExtraInfo),
// dataReceived, loadingFinished — for the main document AND every subresource,
// with the persona's request headers, wire-case response headers, Chrome's
// `N.N` subresource request ids, and the full response field set.
// ===========================================================================

/// The persona-derived request headers Chrome sends, built ONCE per target
/// from the active fp persona (never hardcoded — readme.md hard constraint 3:
/// fingerprint profile-consistent everywhere).
#[derive(Debug, Clone)]
pub struct PersonaHeaders {
    pub user_agent: String,
    pub sec_ch_ua: String,
    pub sec_ch_ua_mobile: String,
    pub sec_ch_ua_platform: String,
    pub accept_language: String,
}

impl PersonaHeaders {
    pub fn from_persona(p: &Persona) -> Self {
        // sec-ch-ua: `"Chromium";v="131", "Not_A Brand";v="24"` — every brand
        // quoted with its `;v=` version (GREASE included), comma-joined.
        let sec_ch_ua = p
            .ua_client_hints
            .brands
            .iter()
            .map(|b| format!("\"{}\";v=\"{}\"", b.brand, b.version))
            .collect::<Vec<_>>()
            .join(", ");
        let sec_ch_ua_mobile = if p.ua_client_hints.mobile { "?1" } else { "?0" }.to_string();
        let sec_ch_ua_platform = format!("\"{}\"", p.ua_client_hints.platform);
        // Accept-Language: Chrome serialises the language list as
        // `en-US,en;q=0.9` (primary full, the rest at q=0.9).
        let accept_language = if p.languages.is_empty() {
            "en-US,en;q=0.9".to_string()
        } else {
            let mut it = p.languages.iter();
            let first = it.next().cloned().unwrap_or_default();
            let rest: Vec<String> = it.map(|l| format!("{};q=0.9", l)).collect();
            if rest.is_empty() {
                first
            } else {
                format!("{},{}", first, rest.join(","))
            }
        };
        Self {
            user_agent: p.user_agent.clone(),
            sec_ch_ua,
            sec_ch_ua_mobile,
            sec_ch_ua_platform,
            accept_language,
        }
    }

    /// Insert the 5 persona headers (UA + 3 sec-ch-ua + Accept-Language).
    fn insert_base(&self, m: &mut serde_json::Map<String, Value>) {
        m.insert("User-Agent".into(), json!(self.user_agent));
        m.insert("sec-ch-ua".into(), json!(self.sec_ch_ua));
        m.insert("sec-ch-ua-mobile".into(), json!(self.sec_ch_ua_mobile));
        m.insert("sec-ch-ua-platform".into(), json!(self.sec_ch_ua_platform));
        m.insert("Accept-Language".into(), json!(self.accept_language));
    }

    /// Top-level document navigation headers (6): base + Upgrade-Insecure-Requests.
    pub fn document_headers(&self) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        self.insert_base(&mut m);
        m.insert("Upgrade-Insecure-Requests".into(), json!("1"));
        m
    }

    /// Subresource headers (6): base + Referer (no Upgrade-Insecure-Requests).
    pub fn subresource_headers(&self, referer: &str) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        self.insert_base(&mut m);
        if !referer.is_empty() {
            m.insert("Referer".into(), json!(referer));
        }
        m
    }

    /// Iframe document headers (7): base + Referer + Upgrade-Insecure-Requests.
    pub fn iframe_headers(&self, referer: &str) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        self.insert_base(&mut m);
        if !referer.is_empty() {
            m.insert("Referer".into(), json!(referer));
        }
        m.insert("Upgrade-Insecure-Requests".into(), json!("1"));
        m
    }

    /// Form-POST navigation headers (9): base + Referer +
    /// Upgrade-Insecure-Requests + Content-Type + Origin (Chrome's
    /// urlencoded form-submission request shape).
    pub fn post_headers(&self, referer: &str, origin: &str) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        self.insert_base(&mut m);
        if !referer.is_empty() {
            m.insert("Referer".into(), json!(referer));
        }
        m.insert("Upgrade-Insecure-Requests".into(), json!("1"));
        m.insert(
            "Content-Type".into(),
            json!("application/x-www-form-urlencoded"),
        );
        if !origin.is_empty() {
            m.insert("Origin".into(), json!(origin));
        }
        m
    }
}

/// Which request-header shape a resource uses (Chrome's per-kind key sets).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderKind {
    /// Top-level navigation: 6 headers (Upgrade-Insecure-Requests, no Referer).
    Document,
    /// Subresource (css/js/img/xhr/fetch/favicon): 6 headers (Referer, no UIR).
    Subresource,
    /// Iframe child document: 7 headers (Referer + UIR).
    Iframe,
    /// Form-POST navigation: 9 headers (Referer + UIR + Content-Type + Origin).
    Post,
}

/// The `initiator` shape Chrome reports (drives the field set the M4 diff
/// compares — parser carries url/lineNumber/columnNumber, script a stack).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitiatorKind {
    /// `{"type":"other"}` — top-level navigation / favicon.
    Other,
    /// `{"type":"parser","url":…,"lineNumber":…,"columnNumber":…}`.
    Parser,
    /// `{"type":"script","stack":{"callFrames":[…]}}`.
    Script,
}

impl InitiatorKind {
    pub fn build(self, document_url: &str) -> Value {
        match self {
            InitiatorKind::Other => json!({ "type": "other" }),
            InitiatorKind::Parser => json!({
                "type": "parser",
                "url": document_url,
                "lineNumber": 0,
                "columnNumber": 0,
            }),
            InitiatorKind::Script => json!({
                "type": "script",
                "stack": { "callFrames": [{
                    "functionName": "",
                    "scriptId": "1",
                    "url": document_url,
                    "lineNumber": 0,
                    "columnNumber": 0,
                }] },
            }),
        }
    }
}

/// Build a response-headers JSON map preserving the WIRE casing of each header
/// name (Chrome reports the original case; ours used to lowercase — the M4
/// header-case P2). `pairs` carries the transport's raw header list.
pub fn wire_headers_map(pairs: &[(String, String)]) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    for (n, v) in pairs {
        m.insert(n.clone(), json!(v));
    }
    m
}

/// Chrome's `securityState` for a URL: "secure" for https and potentially
/// trustworthy origins (loopback), "insecure" otherwise.
pub fn security_state_for_url(url: &str) -> &'static str {
    if url.starts_with("https://") || url.starts_with("wss://") {
        return "secure";
    }
    let host = url
        .split("://")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .and_then(|hp| hp.rsplit('@').next())
        .map(|hp| hp.split(':').next().unwrap_or(hp))
        .unwrap_or("");
    if host == "localhost" || host == "127.0.0.1" || host == "[::1]" || host == "::1" {
        return "secure";
    }
    "insecure"
}

/// Chrome's `Network.Response.timing` shape (MonotonicTimeSeconds fields).
/// Values are best-effort; the M4 diff normalises `timing` to its sorted KEY
/// list, so the presence of every key is what matters.
pub fn chrome_timing(request_time: f64) -> Value {
    json!({
        "requestTime": request_time,
        "proxyStart": -1.0, "proxyEnd": -1.0,
        "dnsStart": -1.0, "dnsEnd": -1.0,
        "connectStart": -1.0, "connectEnd": -1.0,
        "sslStart": -1.0, "sslEnd": -1.0,
        "workerStart": -1.0, "workerReady": -1.0,
        "workerFetchStart": -1.0, "workerRespondWithSettled": -1.0,
        "sendStart": 0.0, "sendEnd": 0.0,
        "pushStart": 0.0, "pushEnd": 0.0,
        "receiveHeadersStart": 0.0, "receiveHeadersEnd": 0.0,
    })
}

/// All the engine-known facts about one request at report time. Drives the
/// Chrome-shaped `Network.*` builders.
#[derive(Debug, Clone)]
pub struct ResourceReport {
    pub request_id: String,
    pub loader_id: String,
    pub frame_id: String,
    pub document_url: String,
    pub url: String,
    pub method: String,
    pub resource_type: String,
    pub request_headers: serde_json::Map<String, Value>,
    pub initiator: Value,
    pub has_user_gesture: bool,
    /// Request body for form POSTs (Chrome reports `postData` +
    /// `hasPostData` + `postDataEntries` on requestWillBeSent).
    pub post_data: Option<String>,
    // Response facts (present once the response is known).
    pub status: u16,
    pub status_text: String,
    pub response_headers: serde_json::Map<String, Value>,
    pub mime_type: String,
    pub remote_ip: String,
    pub remote_port: u16,
    pub connection_id: u64,
    pub encoded_data_length: i64,
    pub data_length: i64,
    pub request_time: f64,
    pub security_state: String,
    /// HTTP protocol version: "http/1.1", "h2", "h3", etc.
    pub protocol: String,
}

/// Build the response-side object shared by `responseReceived` and
/// `redirectResponse` (Chrome's full field set).
pub fn chrome_response_object(r: &ResourceReport) -> Value {
    let charset = r
        .mime_type
        .split(';')
        .nth(1)
        .map(|p| p.split('=').nth(1).unwrap_or("").trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "utf-8".to_string());
    json!({
        "url": r.url,
        "status": r.status,
        "statusText": r.status_text,
        "headers": r.response_headers,
        "mimeType": r.mime_type,
        "charset": charset,
        "connectionReused": false,
        "connectionId": r.connection_id,
        "remoteIPAddress": r.remote_ip,
        "remotePort": r.remote_port,
        "fromDiskCache": false,
        "fromServiceWorker": false,
        "fromPrefetchCache": false,
        "encodedDataLength": r.encoded_data_length,
        "timing": chrome_timing(r.request_time),
        "responseTime": r.request_time,
        "protocol": r.protocol,
        "alternateProtocolUsage": "unspecifiedReason",
        "securityState": r.security_state,
    })
}

/// `Network.requestWillBeSent` (full Chrome field set).
pub fn build_request_will_be_sent_event(
    r: &ResourceReport,
    timestamp: cdp_types::Timestamp,
    wall_time: cdp_types::Timestamp,
    redirect_response: Option<&Value>,
) -> Value {
    let mut request = json!({
        "url": r.url,
        "method": r.method,
        "headers": r.request_headers,
        "mixedContentType": "none",
        "initialPriority": "VeryHigh",
        "referrerPolicy": "strict-origin-when-cross-origin",
        "isSameSite": true,
    });
    if let Some(pd) = &r.post_data {
        request["postData"] = json!(pd);
        request["hasPostData"] = json!(true);
        request["postDataEntries"] = json!([{
            "bytes": kyvelix_net::proxy::base64_encode(pd.as_bytes()),
        }]);
    }
    let mut params = json!({
        "requestId": r.request_id,
        // Chrome ALWAYS sets `networkId` (=== requestId for requests without a
        // Fetch.requestPaused). Without it, puppeteer-core's NetworkManager
        // routes the event through `#onRequestWithoutNetworkInstrumentation`,
        // which emits a spurious 'request' event — a request that was never
        // paused — and a user handler calling `continue()` on it throws
        // "Request Interception is not enabled!" (the Puppeteer gate regression).
        "networkId": r.request_id,
        "loaderId": r.loader_id,
        "documentURL": r.document_url,
        "request": request,
        "timestamp": timestamp,
        "wallTime": wall_time,
        "initiator": r.initiator,
        "redirectHasExtraInfo": false,
        "type": r.resource_type,
        "frameId": r.frame_id,
        "hasUserGesture": r.has_user_gesture,
    });
    if let Some(rr) = redirect_response {
        params["redirectResponse"] = rr.clone();
    }
    json!({ "method": "Network.requestWillBeSent", "params": params })
}

/// `Network.requestWillBeSentExtraInfo` — the raw on-the-wire request headers
/// (superset of the redacted `request.headers`).
pub fn build_request_will_be_sent_extra_event(r: &ResourceReport) -> Value {
    json!({
        "method": "Network.requestWillBeSentExtraInfo",
        "params": {
            "requestId": r.request_id,
            "associatedCookies": [],
            "headers": r.request_headers,
            "connectTiming": { "requestTime": r.request_time },
            "siteHasCookieInOtherPartition": false,
        },
    })
}

/// `Network.responseReceivedExtraInfo` — the raw response head.
pub fn build_response_received_extra_event(r: &ResourceReport) -> Value {
    json!({
        "method": "Network.responseReceivedExtraInfo",
        "params": {
            "requestId": r.request_id,
            "blockedCookies": [],
            "headers": r.response_headers,
            "resourceIPAddressSpace": "Local",
            "statusCode": r.status,
            "headersText": "",
            "cookiePartitionKey": {
                "topLevelSite": origin_of(&r.document_url),
                "hasCrossSiteAncestor": false,
            },
            "cookiePartitionKeyOpaque": false,
            "exemptedCookies": [],
        },
    })
}

/// `Network.responseReceived` (full Chrome field set incl. `hasExtraInfo`).
pub fn build_response_received_event(r: &ResourceReport, timestamp: cdp_types::Timestamp) -> Value {
    json!({
        "method": "Network.responseReceived",
        "params": {
            "requestId": r.request_id,
            "loaderId": r.loader_id,
            "timestamp": timestamp,
            "type": r.resource_type,
            "response": chrome_response_object(r),
            "hasExtraInfo": true,
            "frameId": r.frame_id,
        },
    })
}

/// `Network.dataReceived`.
pub fn build_data_received(
    request_id: &str,
    timestamp: cdp_types::Timestamp,
    data_length: i64,
    encoded_data_length: i64,
) -> Value {
    json!({
        "method": "Network.dataReceived",
        "params": {
            "requestId": request_id,
            "timestamp": timestamp,
            "dataLength": data_length,
            "encodedDataLength": encoded_data_length,
        },
    })
}

/// The scheme+host[:port] origin of a URL (for cookiePartitionKey.topLevelSite).
fn origin_of(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.split('/').next().unwrap_or(rest);
            format!("{}://{}", scheme, host)
        }
        None => url.to_string(),
    }
}

/// Response facts the transport knows about one completed subresource fetch.
#[derive(Debug, Clone, Default)]
pub struct SubresourceResp {
    pub status: u16,
    pub status_text: String,
    /// Raw response headers in WIRE case (name, value) pairs.
    pub headers: Vec<(String, String)>,
    pub mime_type: String,
    pub remote_ip: String,
    pub remote_port: u16,
    /// Decoded body length (dataReceived.dataLength).
    pub body_len: i64,
    /// The URL the redirect chain ended on (adopted as the response URL).
    pub final_url: Option<String>,
    /// HTTP protocol version: "http/1.1", "h2", "h3", etc.
    pub protocol: String,
}

/// Per-target Network reporter: mints Chrome-shaped ids, holds the active
/// commit's loader/frame/document context, and queues fully-built CDP events
/// for the dispatcher to drain onto the session.
pub struct NetReporter {
    queue: std::sync::Mutex<Vec<Value>>,
    /// ResourceReports for HAR entry creation (Kyvelix.harStart/harStop).
    reports: std::sync::Mutex<Vec<ResourceReport>>,
    ctx: std::sync::Mutex<ReporterCtx>,
    req_seq: std::sync::atomic::AtomicU64,
    /// Numeric base for subresource request ids (Chrome's `N.N` shape).
    req_base: u64,
    enabled: Arc<AtomicBool>,
    /// Mirrors `NetState::fetch_enabled` (Fetch.enable/disable) so the
    /// reporter can pause subresource requests for Chrome parity.
    fetch_enabled: Arc<AtomicBool>,
    persona: PersonaHeaders,
}

#[derive(Debug, Default)]
struct ReporterCtx {
    loader_id: String,
    frame_id: String,
    document_url: String,
    /// KYVELIX-W296A: the URL of the document that OWNS the resource-timing
    /// entries this reporter mints. Separate from `document_url` because that
    /// one also drives the Sec-Fetch/persona headers of the request (it must
    /// stay the committing document's), while resource timing is
    /// per-DOCUMENT: a frame's subresources belong to the FRAME's buffer, not
    /// the embedding page's. Kept in its own field so pointing it at a frame
    /// cannot change a single request header.
    perf_document_url: String,
}

impl NetReporter {
    pub fn new(
        persona: &Persona,
        enabled: Arc<AtomicBool>,
        fetch_enabled: Arc<AtomicBool>,
        req_base: u64,
    ) -> Self {
        Self {
            queue: std::sync::Mutex::new(Vec::new()),
            reports: std::sync::Mutex::new(Vec::new()),
            ctx: std::sync::Mutex::new(ReporterCtx::default()),
            req_seq: std::sync::atomic::AtomicU64::new(0),
            req_base,
            enabled,
            fetch_enabled,
            persona: PersonaHeaders::from_persona(persona),
        }
    }

    /// Update the active commit's loader/frame/document context. Called at the
    /// start of every commit so subresource events carry the right ids.
    pub fn set_context(&self, loader_id: String, frame_id: String, document_url: String) {
        let mut c = self.ctx.lock().unwrap();
        c.loader_id = loader_id;
        c.frame_id = frame_id;
        c.document_url = document_url.clone();
        c.perf_document_url = document_url;
    }

    /// KYVELIX-W296A: repoint ONLY the resource-timing owner (see
    /// [`ReporterCtx::perf_document_url`]). Called when a frame realm loads its
    /// document: from then on the resources that realm fetches are stamped with
    /// the FRAME's URL, so the frame's
    /// `performance.getEntriesByType('resource')` sees its own entries and the
    /// parent's stay in the parent's buffer (WPT
    /// fetch/compression-dictionary/dictionary-fetch-timing-001). Request
    /// headers are untouched.
    pub fn set_perf_document_url(&self, document_url: String) {
        let mut c = self.ctx.lock().unwrap();
        c.perf_document_url = document_url;
    }

    /// Mint the next subresource request id (Chrome's `N.N` shape).
    pub fn next_request_id(&self) -> String {
        let n = self.req_seq.fetch_add(1, Ordering::Relaxed) + 1;
        format!("{}.{}", self.req_base, n)
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// True while Fetch interception is enabled (Chrome pauses every request).
    pub fn fetch_enabled(&self) -> bool {
        self.fetch_enabled.load(Ordering::Relaxed)
    }

    pub fn persona(&self) -> &PersonaHeaders {
        &self.persona
    }

    /// Drain queued events (the dispatcher calls this after each commit /
    /// Runtime call and pushes them onto the session).
    pub fn take(&self) -> Vec<Value> {
        std::mem::take(&mut *self.queue.lock().unwrap())
    }

    /// Drain recorded ResourceReports for HAR entry creation.
    pub fn take_reports(&self) -> Vec<ResourceReport> {
        std::mem::take(&mut *self.reports.lock().unwrap())
    }

    /// Report a full subresource lifecycle in Chrome's per-resource order:
    /// requestWillBeSent → requestWillBeSentExtraInfo → responseReceivedExtraInfo
    /// → responseReceived → dataReceived → loadingFinished. Returns the minted
    /// request id (empty when reporting is disabled).
    pub fn report_subresource(
        &self,
        url: &str,
        method: &str,
        resource_type: &str,
        header_kind: HeaderKind,
        initiator_kind: InitiatorKind,
        resp: Option<&SubresourceResp>,
    ) -> String {
        self.report_subresource_with_post(url, method, resource_type, header_kind, initiator_kind, resp, None)
    }

    /// KYVELIX-M4-NETREPORT: like [`report_subresource`] but carries a request
    /// body (form POST) so `requestWillBeSent` gets Chrome's postData fields.
    pub fn report_subresource_with_post(
        &self,
        url: &str,
        method: &str,
        resource_type: &str,
        header_kind: HeaderKind,
        initiator_kind: InitiatorKind,
        resp: Option<&SubresourceResp>,
        post_data: Option<&str>,
    ) -> String {
        let (loader_id, frame_id, document_url, perf_document_url) = {
            let c = self.ctx.lock().unwrap();
            (
                c.loader_id.clone(),
                c.frame_id.clone(),
                c.document_url.clone(),
                c.perf_document_url.clone(),
            )
        };
        let request_id = self.next_request_id();
        let request_headers = match header_kind {
            HeaderKind::Document => self.persona.document_headers(),
            HeaderKind::Subresource => self.persona.subresource_headers(&document_url),
            HeaderKind::Iframe => self.persona.iframe_headers(&document_url),
            HeaderKind::Post => {
                self.persona
                    .post_headers(&document_url, &origin_of(&document_url))
            }
        };
        let initiator = initiator_kind.build(&document_url);
        let ts = cdp_types::now_timestamp();
        let resp = resp.cloned().unwrap_or_default();
        let resp_url = resp.final_url.clone().unwrap_or_else(|| url.to_string());
        let report = ResourceReport {
            request_id: request_id.clone(),
            loader_id,
            frame_id,
            // KYVELIX-W296A: the resource-timing owner, which for a frame
            // realm's fetches is the FRAME's document (see
            // [`ReporterCtx::perf_document_url`]). The request headers above
            // still come from the committing document.
            document_url: perf_document_url,
            url: resp_url,
            method: method.to_string(),
            resource_type: resource_type.to_string(),
            request_headers,
            initiator,
            has_user_gesture: false,
            post_data: post_data.map(|s| s.to_string()),
            status: if resp.status == 0 { 200 } else { resp.status },
            status_text: if resp.status_text.is_empty() {
                "OK".to_string()
            } else {
                resp.status_text.clone()
            },
            response_headers: wire_headers_map(&resp.headers),
            mime_type: if resp.mime_type.is_empty() {
                "text/plain".to_string()
            } else {
                resp.mime_type.clone()
            },
            remote_ip: if resp.remote_ip.is_empty() {
                "127.0.0.1".to_string()
            } else {
                resp.remote_ip.clone()
            },
            remote_port: resp.remote_port,
            connection_id: 1,
            encoded_data_length: resp.body_len,
            data_length: resp.body_len,
            request_time: ts,
            security_state: security_state_for_url(url).to_string(),
            protocol: if resp.protocol.is_empty() { "http/1.1".to_string() } else { resp.protocol.clone() },
        };
        // KYVELIX-W95A: PerformanceResourceTiming entries are NOT a
        // Network-domain feature — `performance.getEntriesByType('resource')`
        // must observe every subresource even when Network.enable was never
        // sent. WPT css/cssom/CSSStyleSheet-constructable*.html read the entry
        // list from a promise_test, long after the commit-path drain, so the
        // report has to be queued at FETCH time. With reporting off only the
        // report is queued; the CDP event stream stays empty.
        if !self.enabled() {
            if let Ok(mut rs) = self.reports.lock() {
                if rs.len() < 1000 {
                    rs.push(report);
                }
            }
            return String::new();
        }
        let mut events = vec![
            build_request_will_be_sent_event(&report, ts, ts, None),
            build_request_will_be_sent_extra_event(&report),
            build_response_received_extra_event(&report),
            build_response_received_event(&report, ts),
            build_data_received(&report.request_id, ts, report.data_length, 0),
            build_loading_finished(&report.request_id, ts, report.encoded_data_length),
        ];
        // Chrome pauses EVERY request (not just the document) while Fetch
        // interception is enabled. Without this, a subresource that arrives
        // after the main navigation completes gets its `requestWillBeSent`
        // turned into a late 'request' event by puppeteer-core — created with
        // `allowInterception=false` once `setRequestInterception(false)` is in
        // flight — and a user handler calling `continue()` throws
        // "Request Interception is not enabled!" (the Puppeteer gate
        // regression). Our Fetch.continueRequest/abortRequest are no-ops (we
        // never hold a request), so pausing is purely an event-parity fix.
        // Gated on the REPORTER (Network.enable), not the live Fetch flag:
        // puppeteer-core keeps Network enabled after `Fetch.disable` and
        // AUTO-CONTINUES requestPaused events that arrive once the user has
        // disabled interception (NetworkManager.js:265) — which is exactly
        // how Chrome's late subresource pauses are absorbed. Pausing only
        // while the Fetch flag is live re-introduces the spurious 'request'.
        if self.enabled() {
            let paused = json!({
                "method": "Fetch.requestPaused",
                "params": {
                    "requestId": report.request_id,
                    "networkId": report.request_id,
                    "request": {
                        "url": report.url,
                        "method": report.method,
                        "headers": report.request_headers,
                        "initialPriority": "High",
                        "referrerPolicy": "strict-origin-when-cross-origin",
                    },
                    "frameId": report.frame_id,
                    "resourceType": report.resource_type,
                },
            });
            events.insert(0, paused);
        }
        self.queue.lock().unwrap().extend(events);
        self.reports.lock().unwrap().push(report);
        request_id
    }

    /// Report a failed subresource (requestWillBeSent + loadingFailed).
    pub fn report_subresource_failed(
        &self,
        url: &str,
        method: &str,
        resource_type: &str,
        header_kind: HeaderKind,
        initiator_kind: InitiatorKind,
        error_text: &str,
    ) {
        if !self.enabled() {
            return;
        }
        let (loader_id, frame_id, document_url, perf_document_url) = {
            let c = self.ctx.lock().unwrap();
            (
                c.loader_id.clone(),
                c.frame_id.clone(),
                c.document_url.clone(),
                c.perf_document_url.clone(),
            )
        };
        let request_id = self.next_request_id();
        let request_headers = match header_kind {
            HeaderKind::Document => self.persona.document_headers(),
            HeaderKind::Subresource => self.persona.subresource_headers(&document_url),
            HeaderKind::Iframe => self.persona.iframe_headers(&document_url),
            HeaderKind::Post => {
                self.persona
                    .post_headers(&document_url, &origin_of(&document_url))
            }
        };
        let initiator = initiator_kind.build(&document_url);
        let ts = cdp_types::now_timestamp();
        let report = ResourceReport {
            request_id: request_id.clone(),
            loader_id,
            frame_id,
            // KYVELIX-W296A: resource-timing owner (see
            // [`ReporterCtx::perf_document_url`]).
            document_url: perf_document_url,
            url: url.to_string(),
            method: method.to_string(),
            resource_type: resource_type.to_string(),
            request_headers,
            initiator,
            has_user_gesture: false,
            post_data: None,
            status: 0,
            status_text: String::new(),
            response_headers: serde_json::Map::new(),
            mime_type: String::new(),
            remote_ip: String::new(),
            remote_port: 0,
            connection_id: 0,
            encoded_data_length: 0,
            data_length: 0,
            request_time: ts,
            security_state: security_state_for_url(url).to_string(),
            protocol: "http/1.1".to_string(),
        };
        let events = vec![
            build_request_will_be_sent_event(&report, ts, ts, None),
            build_request_will_be_sent_extra_event(&report),
            build_loading_failed(&request_id, ts, resource_type, error_text, Some(false)),
        ];
        self.queue.lock().unwrap().extend(events);
        self.reports.lock().unwrap().push(report);
    }
}

/// A random 32-hex token (Chrome's document requestId/loaderId shape).
pub fn hex_token_32() -> String {
    // Mix a few entropy sources into 16 bytes → 32 lowercase hex chars.
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    seed ^= (&seed as *const u64 as u64).wrapping_mul(0x9E3779B97F4A7C15);
    seed ^= HEX_TOKEN_COUNTER.fetch_add(0x9E3779B97F4A7C15, Ordering::Relaxed);
    let mut out = String::with_capacity(32);
    let mut x = seed;
    for _ in 0..4 {
        // xorshift64* draw → 16 hex chars per draw.
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        let v = x.wrapping_mul(0x2545F4914F6CDD1D);
        out.push_str(&format!("{:016x}", v));
    }
    out.truncate(32);
    out
}

static HEX_TOKEN_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    #[tokio::test]
    async fn cookie_set_get_roundtrip() {
        let mut state = NetState::new();

        // Set a cookie
        let set_params = json!({
            "cookies": [{
                "name": "session_id",
                "value": "abc123",
                "domain": "example.com",
                "path": "/",
                "secure": true,
                "httpOnly": true,
                "sameSite": "Lax",
            }]
        });
        let (result, _) = dispatch("Network.setCookies", &set_params, &mut state).await.unwrap();
        assert_eq!(result, json!({}));

        // Get cookies
        let get_params = json!({
            "urls": ["https://example.com/"]
        });
        let (result, _) = dispatch("Network.getCookies", &get_params, &mut state).await.unwrap();
        let cookies = result.get("cookies").and_then(|v| v.as_array()).unwrap();
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0]["name"], "session_id");
        assert_eq!(cookies[0]["value"], "abc123");
        assert_eq!(cookies[0]["domain"], "example.com");
    }

    #[tokio::test]
    async fn input_mouse_event_validation() {
        let mut state = NetState::new();

        // Valid mouse event
        let params = json!({
            "type": "mousePressed",
            "x": 100,
            "y": 200,
            "button": "left",
            "clickCount": 1,
        });
        let (result, _) = dispatch("Input.dispatchMouseEvent", &params, &mut state).await.unwrap();
        assert_eq!(result, json!({}));
        assert_eq!(state.input_log.len(), 1);

        // Invalid mouse event type
        let params = json!({
            "type": "mouseInvalid",
            "x": 100,
            "y": 200,
        });
        let (result, _) = dispatch("Input.dispatchMouseEvent", &params, &mut state).await.unwrap();
        assert!(result.get("error").is_some());
    }

    #[tokio::test]
    async fn input_key_event_validation() {
        let mut state = NetState::new();

        // Valid key event
        let params = json!({
            "type": "keyDown",
            "key": "Enter",
            "code": "Enter",
        });
        let (result, _) = dispatch("Input.dispatchKeyEvent", &params, &mut state).await.unwrap();
        assert_eq!(result, json!({}));
        assert_eq!(state.input_log.len(), 1);

        // Invalid key event type
        let params = json!({
            "type": "keyInvalid",
        });
        let (result, _) = dispatch("Input.dispatchKeyEvent", &params, &mut state).await.unwrap();
        assert!(result.get("error").is_some());
    }

    #[tokio::test]
    async fn input_insert_text() {
        let mut state = NetState::new();

        let params = json!({
            "text": "hello world",
        });
        let (result, _) = dispatch("Input.insertText", &params, &mut state).await.unwrap();
        assert_eq!(result, json!({}));
        assert_eq!(state.input_log.len(), 1);
        assert_eq!(state.input_log[0]["params"]["text"], "hello world");
    }

    #[tokio::test]
    async fn network_enable_disable() {
        let mut state = NetState::new();

        let (result, _) = dispatch("Network.enable", &json!({}), &mut state).await.unwrap();
        assert_eq!(result, json!({}));
        assert!(state.network_enabled);

        let (result, _) = dispatch("Network.disable", &json!({}), &mut state).await.unwrap();
        assert_eq!(result, json!({}));
        assert!(!state.network_enabled);
    }

    #[tokio::test]
    async fn fetch_enable_disable() {
        let mut state = NetState::new();

        let (result, _) = dispatch("Fetch.enable", &json!({}), &mut state).await.unwrap();
        assert_eq!(result, json!({}));
        assert!(state.fetch_enabled);

        let (result, _) = dispatch("Fetch.disable", &json!({}), &mut state).await.unwrap();
        assert_eq!(result, json!({}));
        assert!(!state.fetch_enabled);
    }

    #[tokio::test]
    async fn set_cache_disabled() {
        let mut state = NetState::new();

        let (result, _) = dispatch("Network.setCacheDisabled", &json!({ "cacheDisabled": true }), &mut state).await.unwrap();
        assert_eq!(result, json!({}));
        assert!(state.cache_disabled);

        let (result, _) = dispatch("Network.setCacheDisabled", &json!({ "cacheDisabled": false }), &mut state).await.unwrap();
        assert_eq!(result, json!({}));
        assert!(!state.cache_disabled);
    }

    #[test]
    fn notification_builders_shape() {
        let req = cdp_types::CdpRequest {
            url: "http://example.com/".into(),
            method: "GET".into(),
            headers: Map::new(),
            post_data: None,
        };
        let resp = cdp_types::CdpResponse {
            url: "http://example.com/".into(),
            status: 200,
            status_text: "OK".into(),
            headers: Map::new(),
            mime_type: "text/html".into(),
            encoded_data_length: 100,
            protocol: "http/1.1".into(),
        };

        let ev1 = build_request_will_be_sent("req1", "loader1", "http://example.com/", &req, 1.0, 1.0, None);
        assert_eq!(ev1["method"], "Network.requestWillBeSent");
        assert_eq!(ev1["params"]["requestId"], "req1");

        let ev2 = build_response_received("req1", "loader1", 1.0, "Document", &resp);
        assert_eq!(ev2["method"], "Network.responseReceived");
        assert_eq!(ev2["params"]["requestId"], "req1");

        let ev3 = build_loading_finished("req1", 1.0, 100);
        assert_eq!(ev3["method"], "Network.loadingFinished");
        assert_eq!(ev3["params"]["encodedDataLength"], 100);

        let ev4 = build_loading_failed("req1", 1.0, "Document", "net::ERR_CONNECTION_REFUSED", Some(true));
        assert_eq!(ev4["method"], "Network.loadingFailed");
        assert_eq!(ev4["params"]["errorText"], "net::ERR_CONNECTION_REFUSED");
        assert_eq!(ev4["params"]["canceled"], true);
    }

    // ---- KYVELIX-M4-NETREPORT: Chrome-parity event builders ----

    fn sample_report() -> ResourceReport {
        ResourceReport {
            request_id: "1000.1".into(),
            loader_id: "abc123".into(),
            frame_id: "frame1".into(),
            document_url: "http://127.0.0.1:9500/chrome-ref/simple.html".into(),
            url: "http://127.0.0.1:9500/chrome-ref/style.css".into(),
            method: "GET".into(),
            resource_type: "Stylesheet".into(),
            request_headers: {
                let mut m = serde_json::Map::new();
                m.insert("User-Agent".into(), serde_json::json!("UA"));
                m
            },
            initiator: serde_json::json!({ "type": "parser", "url": "http://127.0.0.1:9500/chrome-ref/simple.html", "lineNumber": 7, "columnNumber": 52 }),
            has_user_gesture: false,
            post_data: None,
            status: 200,
            status_text: "OK".into(),
            response_headers: {
                let mut m = serde_json::Map::new();
                m.insert("Content-Type".into(), serde_json::json!("text/css"));
                m
            },
            mime_type: "text/css".into(),
            remote_ip: "127.0.0.1".into(),
            remote_port: 9500,
            connection_id: 1,
            encoded_data_length: 54,
            data_length: 54,
            request_time: 1234.5,
            security_state: "secure".into(),
            protocol: "http/1.1".into(),
        }
    }

    #[test]
    fn request_will_be_sent_event_has_chrome_fields() {
        let r = sample_report();
        let ev = build_request_will_be_sent_event(&r, 1.0, 1.0, None);
        assert_eq!(ev["method"], "Network.requestWillBeSent");
        let p = &ev["params"];
        assert_eq!(p["requestId"], "1000.1");
        assert_eq!(p["type"], "Stylesheet");
        assert_eq!(p["request"]["isSameSite"], true);
        assert_eq!(p["request"]["mixedContentType"], "none");
        assert_eq!(p["redirectHasExtraInfo"], false);
        assert!(p.get("redirectResponse").is_none());
    }

    #[test]
    fn request_will_be_sent_post_data_fields() {
        let mut r = sample_report();
        r.post_data = Some("field=value".into());
        let ev = build_request_will_be_sent_event(&r, 1.0, 1.0, None);
        let req = &ev["params"]["request"];
        assert_eq!(req["postData"], "field=value");
        assert_eq!(req["hasPostData"], true);
        assert_eq!(req["postDataEntries"][0]["bytes"], "ZmllbGQ9dmFsdWU=");
        // No post_data → no post fields.
        let r2 = sample_report();
        let ev2 = build_request_will_be_sent_event(&r2, 1.0, 1.0, None);
        assert!(ev2["params"]["request"].get("postData").is_none());
    }

    #[test]
    fn extra_info_and_data_received_shapes() {
        let r = sample_report();
        let rws = build_request_will_be_sent_extra_event(&r);
        assert_eq!(rws["method"], "Network.requestWillBeSentExtraInfo");
        assert!(rws["params"]["associatedCookies"].is_array());
        assert!(rws["params"]["connectTiming"]["requestTime"].is_number());

        let rre = build_response_received_extra_event(&r);
        assert_eq!(rre["method"], "Network.responseReceivedExtraInfo");
        assert_eq!(rre["params"]["statusCode"], 200);
        assert_eq!(rre["params"]["resourceIPAddressSpace"], "Local");

        let dr = build_data_received("1000.1", 2.0, 54, 0);
        assert_eq!(dr["params"]["dataLength"], 54);
        assert_eq!(dr["params"]["encodedDataLength"], 0);
    }

    #[test]
    fn response_received_event_full_fields() {
        let r = sample_report();
        let ev = build_response_received_event(&r, 3.0);
        assert_eq!(ev["method"], "Network.responseReceived");
        let resp = &ev["params"]["response"];
        assert_eq!(ev["params"]["hasExtraInfo"], true);
        assert_eq!(ev["params"]["frameId"], "frame1");
        // Full Chrome response field set.
        assert_eq!(resp["charset"], "utf-8");
        assert_eq!(resp["remoteIPAddress"], "127.0.0.1");
        assert_eq!(resp["remotePort"], 9500);
        assert_eq!(resp["securityState"], "secure");
        assert_eq!(resp["fromServiceWorker"], false);
        assert_eq!(resp["alternateProtocolUsage"], "unspecifiedReason");
        assert!(resp["timing"].is_object());
        assert!(resp["responseTime"].is_number());
        // Wire-case header preserved.
        assert_eq!(resp["headers"]["Content-Type"], "text/css");
    }

    #[test]
    fn charset_extracted_from_content_type() {
        let mut r = sample_report();
        r.mime_type = "text/css".into();
        r.response_headers.insert("Content-Type".into(), serde_json::json!("text/css; charset=iso-8859-1"));
        // chrome_response_object derives charset from mime_type params; feed it.
        r.mime_type = "text/css; charset=iso-8859-1".into();
        let ev = build_response_received_event(&r, 1.0);
        assert_eq!(ev["params"]["response"]["charset"], "iso-8859-1");
    }

    #[test]
    fn persona_headers_match_chrome_key_sets() {
        let persona = Persona::from_profile(
            kyvelix_fp::persona::PersonaProfile::Chrome131Win11,
            0xDEADBEEF,
        );
        let ph = PersonaHeaders::from_persona(&persona);
        let doc = ph.document_headers();
        let doc_keys: Vec<String> = doc.keys().cloned().collect();
        assert_eq!(doc_keys.len(), 6);
        for k in ["User-Agent", "sec-ch-ua", "sec-ch-ua-mobile", "sec-ch-ua-platform", "Accept-Language", "Upgrade-Insecure-Requests"] {
            assert!(doc.contains_key(k), "document header missing {k}");
        }
        assert!(!doc.contains_key("Referer"));

        let sub = ph.subresource_headers("http://127.0.0.1:9500/x.html");
        assert_eq!(sub.keys().count(), 6);
        assert!(sub.contains_key("Referer"));
        assert!(!sub.contains_key("Upgrade-Insecure-Requests"));

        let ifr = ph.iframe_headers("http://127.0.0.1:9500/x.html");
        assert_eq!(ifr.keys().count(), 7);
        assert!(ifr.contains_key("Referer"));
        assert!(ifr.contains_key("Upgrade-Insecure-Requests"));

        let post = ph.post_headers("http://127.0.0.1:9500/x.html", "http://127.0.0.1:9500");
        assert_eq!(post.keys().count(), 9);
        for k in ["Referer", "Upgrade-Insecure-Requests", "Content-Type", "Origin"] {
            assert!(post.contains_key(k), "post header missing {k}");
        }
        assert_eq!(post["Content-Type"], "application/x-www-form-urlencoded");
        assert_eq!(post["Origin"], "http://127.0.0.1:9500");
    }

    #[test]
    fn reporter_mints_nn_ids_and_queues_lifecycle() {
        let persona = Persona::from_profile(
            kyvelix_fp::persona::PersonaProfile::Chrome131Win11,
            0xDEADBEEF,
        );
        let enabled = Arc::new(AtomicBool::new(true));
        let reporter = NetReporter::new(&persona, enabled, Arc::new(AtomicBool::new(false)), 4242);
        reporter.set_context("loaderHEX".into(), "frameHEX".into(), "http://127.0.0.1:9500/a.html".into());

        // Disabled reporter emits nothing.
        let off = NetReporter::new(&persona, Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)), 1);
        assert_eq!(off.report_subresource("http://x/y.css", "GET", "Stylesheet", HeaderKind::Subresource, InitiatorKind::Parser, None), "");
        assert!(off.take().is_empty());

        let resp = SubresourceResp {
            status: 200,
            status_text: "OK".into(),
            headers: vec![("Content-Type".into(), "text/css".into())],
            mime_type: "text/css".into(),
            remote_ip: "127.0.0.1".into(),
            remote_port: 9500,
            body_len: 54,
            final_url: None,
            protocol: "http/1.1".into(),
        };
        let id1 = reporter.report_subresource("http://127.0.0.1:9500/a.css", "GET", "Stylesheet", HeaderKind::Subresource, InitiatorKind::Parser, Some(&resp));
        let id2 = reporter.report_subresource("http://127.0.0.1:9500/b.js", "GET", "Script", HeaderKind::Subresource, InitiatorKind::Parser, Some(&resp));
        assert_eq!(id1, "4242.1");
        assert_eq!(id2, "4242.2");
        let events = reporter.take();
        // 7 events per resource: the Chrome-parity `Fetch.requestPaused`
        // (emitted whenever the reporter is armed — see report_subresource)
        // followed by the 6-event Network lifecycle, in Chrome's order.
        assert_eq!(events.len(), 14);
        let methods: Vec<&str> = events.iter().map(|e| e["method"].as_str().unwrap()).collect();
        assert_eq!(&methods[0..7], &[
            "Fetch.requestPaused",
            "Network.requestWillBeSent",
            "Network.requestWillBeSentExtraInfo",
            "Network.responseReceivedExtraInfo",
            "Network.responseReceived",
            "Network.dataReceived",
            "Network.loadingFinished",
        ]);
        // Drained queue is empty afterwards.
        assert!(reporter.take().is_empty());
    }

    #[test]
    fn hex_token_32_shape() {
        let t = hex_token_32();
        assert_eq!(t.len(), 32);
        assert!(t.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        // Distinct across calls.
        assert_ne!(t, hex_token_32());
    }
}