//! Plain serializable payloads for the CDP `Network` domain.
//!
//! Data only — event emission/dispatch wiring lives in the `cdp` crate.
//! Field names are camelCase to match Chrome's protocol JSON exactly.

use serde::{Deserialize, Serialize};
use serde_json::json;
use url::Url;

use crate::content_encoding;
use crate::h1::{Request, Response};

/// Seconds since Unix epoch (CDP `Network.TimeSinceEpoch` / `MonotonicTime`).
pub type Timestamp = f64;

// Module-level process-start base for CDP MonotonicTime.
/// Initialized on first call to `now_timestamp()` (which happens early during
/// the first network request, well before firstPaint is recorded).
use std::sync::{LazyLock, Once};
static MONOTONIC_BASE: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);
static MONOTONIC_INIT: Once = Once::new();

fn ensure_monotonic_base_init() {
    MONOTONIC_INIT.call_once(|| {
        // Force initialization of MONOTONIC_BASE by accessing it.
        let _ = &*MONOTONIC_BASE;
    });
}

pub fn now_timestamp() -> Timestamp {
    ensure_monotonic_base_init();
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Chrome's `wallTime` unit: SECONDS since the Unix epoch.
pub fn now_wall_time() -> Timestamp {
    now_timestamp()
}

/// Chrome's `responseTime` unit: MILLISECONDS since the Unix epoch.
///
/// A separate helper from [`now_wall_time`] because Chrome does not use one
/// unit for both — see [`ResponseFacts::response_time`].
pub fn now_response_time() -> f64 {
    now_timestamp() * 1000.0
}

/// Chrome's `MonotonicTime`: seconds since this process started.
///
/// Reported as `timing.requestTime` and as the event's `timestamp`. The
/// absolute origin is irrelevant (Chrome's own is time-since-boot, ~1e6 in the
/// captured fixtures); what matters is that it is monotonic and NOT an epoch
/// clock, so it can never be confused with `wallTime`.
pub fn monotonic_time() -> Timestamp {
    MONOTONIC_BASE.elapsed().as_secs_f64()
}

/// Convert a `std::time::Instant` to CDP `MonotonicTime` (seconds since process start).
/// Uses the same process-start base as `monotonic_time()`.
pub fn instant_to_monotonic(instant: std::time::Instant) -> Timestamp {
    instant.saturating_duration_since(*MONOTONIC_BASE).as_secs_f64()
}

/// Chrome's `securityState` for one request.
///
/// `https`/`wss` are secure, and so is plain `http` served from a loopback
/// host — Chrome treats `localhost` / `127.0.0.1` / `[::1]` as potentially
/// trustworthy origins. Verified against the captured fixtures: every one of
/// them is plain `http://127.0.0.1:9519` and Chrome reported `"secure"`.
pub fn chrome_security_state(url: &Url) -> &'static str {
    if crate::url::is_secure(url) {
        return "secure";
    }
    match url.host_str() {
        Some("localhost" | "127.0.0.1" | "::1" | "[::1]") => "secure",
        _ => "insecure",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CdpRequest {
    pub url: String,
    pub method: String,
    pub headers: serde_json::Map<String, serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_data: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CdpResponse {
    pub url: String,
    pub status: u16,
    pub status_text: String,
    pub headers: serde_json::Map<String, serde_json::Value>,
    pub mime_type: String,
    #[serde(rename = "encodedDataLength")]
    pub encoded_data_length: i64,
    pub protocol: String,
}

/// `Network.requestWillBeSent`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestWillBeSent {
    pub request_id: String,
    pub loader_id: String,
    pub document_url: String,
    pub request: CdpRequest,
    pub timestamp: Timestamp,
    pub wall_time: Timestamp,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirect_response: Option<CdpResponse>,
}

/// `Network.responseReceived`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResponseReceived {
    pub request_id: String,
    pub loader_id: String,
    pub timestamp: Timestamp,
    #[serde(rename = "type")]
    pub resource_type: String,
    pub response: CdpResponse,
}

/// `Network.loadingFinished`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadingFinished {
    pub request_id: String,
    pub timestamp: Timestamp,
    pub encoded_data_length: i64,
}

/// `Network.loadingFailed` — `error_text` must be a Chrome-style `net::ERR_*`
/// string; Playwright asserts on exact values.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadingFailed {
    pub request_id: String,
    pub timestamp: Timestamp,
    #[serde(rename = "type")]
    pub resource_type: String,
    pub error_text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canceled: Option<bool>,
}

impl From<&Request> for CdpRequest {
    fn from(r: &Request) -> Self {
        Self {
            url: r.url.to_string(),
            method: r.method.clone(),
            headers: headers_to_json(&r.headers),
            post_data: if r.body.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(&r.body).into_owned())
            },
        }
    }
}

impl CdpResponse {
    pub fn from_response(r: &Response, url: &str) -> Self {
        let mime = r
            .header("Content-Type")
            .and_then(|v| v.split(';').next())
            .unwrap_or("text/plain")
            .trim()
            .to_string();
        Self {
            url: url.to_string(),
            status: r.status,
            status_text: r.reason.clone(),
            headers: headers_to_json(&r.headers),
            mime_type: mime,
            // KYVELIX-W119A: Chrome's real byte count (status line + header
            // block + terminating CRLFCRLF + body), not a `+32` guess.
            encoded_data_length: chrome_encoded_data_length(r, r.is_redirect()),
            protocol: "http/1.1".into(),
        }
    }
}

/// Chrome's `encodedDataLength` for one response.
///
/// Chrome counts the response HEAD block — status line, every header line and
/// the terminating `CRLF CRLF` — plus the body bytes it actually read. For a
/// redirect response the body is never read (the loader follows `Location` as
/// soon as the head is parsed), so the count is the head block only.
///
/// Verified against `tests/fixtures/request-will-be-sent/redirect-chain.json`:
/// the fixture server's 302 head is 199 bytes without the terminator and
/// Chrome reported exactly `203`.
///
/// KYVELIX-W175A: the body term is [`content_encoding::wire_body_len`], not
/// `body.len()`. A `Content-Encoding` response reaches the caller DECODED
/// (the client undoes the coding before handing it over), so counting
/// `body.len()` here would report the inflated size as the transfer size and
/// lose the compression Chrome actually observed on the socket.
pub fn chrome_encoded_data_length(r: &Response, redirect: bool) -> i64 {
    // "HTTP/1.1" (8) + ' ' (1) + status (3) + ' ' (1) + reason + CRLF (2).
    let head = 15 + r.reason.len() + r.headers.to_raw().len() + 2;
    if redirect {
        head as i64
    } else {
        head as i64 + content_encoding::wire_body_len(r) as i64
    }
}

/// Header object for a CDP event, preserving the wire name casing.
///
/// KYVELIX-W119A: Chrome reports header names in `Network.*` events exactly as
/// they were written on the wire (`Upgrade-Insecure-Requests`, `sec-ch-ua`,
/// `Content-Length`, ...) — verified against the captured Chrome-for-Testing
/// 131 fixtures in `tests/fixtures/request-will-be-sent/`. The previous
/// `to_ascii_lowercase()` here diverged from Chrome on every single request.
pub fn headers_to_json(h: &crate::headers::Headers) -> serde_json::Map<String, serde_json::Value> {
    let mut m = serde_json::Map::new();
    for (n, v) in h.iter() {
        m.insert(n.to_string(), serde_json::Value::String(v.to_string()));
    }
    m
}

// ---------------------------------------------------------------------------
// Chrome 131 `Network.requestWillBeSent` — full field set (KYVELIX-W119A)
// ---------------------------------------------------------------------------
// Provenance: every constant, field name and per-type value below was captured
// from a real Chrome-for-Testing 131.0.6778.33 (`--headless=new`, driven by a
// raw CDP `Page.navigate` on a fresh target per case — no playwright, so no
// `Emulation.setUserAgentOverride` and no `referrerPolicy: unsafeUrl`
// artifact). The raw captures live in `crates/net/tests/fixtures/request-will-be-sent/`
// and `crates/net/tests/request_will_be_sent_parity.rs` replays every one of
// them field-by-field.
//
// Chrome 131 does NOT emit `networkId` on `requestWillBeSent` — verified on
// every captured request. The `cdp` crate's own builder adds it deliberately
// as a puppeteer-core compatibility shim (without it puppeteer-core routes the
// event through `#onRequestWithoutNetworkInstrumentation` and emits a spurious
// 'request' event). This builder is the byte-parity reference and therefore
// omits it; keep the shim in mind when the two are consolidated.

/// Chrome's per-resource-type `request.initialPriority`.
///
/// The `Document`/`Stylesheet`/`Script`/`Image`/`Fetch`/`XHR`/`Other` rows are
/// verified against the captured fixtures; anything else falls back to Chrome's
/// neutral `Medium`.
pub fn initial_priority(resource_type: &str) -> &'static str {
    match resource_type {
        "Document" | "Stylesheet" => "VeryHigh",
        "Script" | "Fetch" | "XHR" | "Other" => "High",
        "Image" => "Low",
        _ => "Medium",
    }
}

/// The five persona headers Chrome attaches to every request, plus the
/// per-kind additions (`Upgrade-Insecure-Requests` / `Referer` / form fields).
///
/// Values are derived from the `fp` persona so the Network-domain headers can
/// never drift from the TLS/JS surface of the same identity.
///
/// # Two orderings, both captured
///
/// Chrome reports request headers in `Network.*` events in a DIFFERENT order
/// than it writes them on the wire, and the two orders are not derivable from
/// each other. Both are captured verbatim from Chrome-for-Testing 131
/// (`tests/fixtures/request-will-be-sent/`):
///
/// | kind | CDP report order | wire order |
/// |---|---|---|
/// | document navigation | alphabetical | `sec-ch-ua, sec-ch-ua-mobile, sec-ch-ua-platform, Accept-Language, Upgrade-Insecure-Requests, User-Agent` |
/// | subresource | `sec-ch-ua-platform, Referer, Accept-Language, sec-ch-ua, User-Agent, sec-ch-ua-mobile` | `sec-ch-ua-platform, Accept-Language, sec-ch-ua, User-Agent, sec-ch-ua-mobile, Referer` |
/// | form POST | alphabetical | `sec-ch-ua, sec-ch-ua-mobile, sec-ch-ua-platform, Accept-Language, Origin, Content-Type, Upgrade-Insecure-Requests, User-Agent, Referer` |
///
/// The `*_ordered` accessors return the CDP report order (the M4 gate surface);
/// the `*_wire_ordered` accessors return the wire order (the request bytes).
/// Redirect follow-ups keep the document report order even though Chrome writes
/// them on the wire with `sec-ch-ua*` moved to the end — another captured
/// quirk, reproduced by `tests/request_will_be_sent_parity.rs`.
#[derive(Debug, Clone)]
pub struct PersonaHeaders {
    pub user_agent: String,
    pub sec_ch_ua: String,
    pub sec_ch_ua_mobile: String,
    pub sec_ch_ua_platform: String,
    pub accept_language: String,
}

impl PersonaHeaders {
    pub fn from_persona(p: &kyvelix_fp::persona::Persona) -> Self {
        // sec-ch-ua: every brand quoted with its `;v=` version (GREASE
        // included), comma-joined — byte-identical to the wire header.
        let sec_ch_ua = p
            .ua_client_hints
            .brands
            .iter()
            .map(|b| format!("\"{}\";v=\"{}\"", b.brand, b.version))
            .collect::<Vec<_>>()
            .join(", ");
        let sec_ch_ua_mobile = if p.ua_client_hints.mobile { "?1" } else { "?0" }.to_string();
        let sec_ch_ua_platform = format!("\"{}\"", p.ua_client_hints.platform);
        Self {
            user_agent: p.user_agent.clone(),
            sec_ch_ua,
            sec_ch_ua_mobile,
            sec_ch_ua_platform,
            accept_language: accept_language(&p.languages),
        }
    }

    fn insert_base(&self, m: &mut serde_json::Map<String, serde_json::Value>) {
        m.insert("User-Agent".into(), json!(self.user_agent));
        m.insert("sec-ch-ua".into(), json!(self.sec_ch_ua));
        m.insert("sec-ch-ua-mobile".into(), json!(self.sec_ch_ua_mobile));
        m.insert("sec-ch-ua-platform".into(), json!(self.sec_ch_ua_platform));
        m.insert("Accept-Language".into(), json!(self.accept_language));
    }

    /// Top-level document navigation (6 headers): base + Upgrade-Insecure-Requests.
    pub fn document_headers(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut m = serde_json::Map::new();
        self.insert_base(&mut m);
        m.insert("Upgrade-Insecure-Requests".into(), json!("1"));
        m
    }

    /// Subresource (6 headers): base + Referer, no Upgrade-Insecure-Requests.
    pub fn subresource_headers(&self, referer: &str) -> serde_json::Map<String, serde_json::Value> {
        let mut m = serde_json::Map::new();
        self.insert_base(&mut m);
        if !referer.is_empty() {
            m.insert("Referer".into(), json!(referer));
        }
        m
    }

    /// Iframe document (7 headers): base + Referer + Upgrade-Insecure-Requests.
    pub fn iframe_headers(&self, referer: &str) -> serde_json::Map<String, serde_json::Value> {
        let mut m = serde_json::Map::new();
        self.insert_base(&mut m);
        if !referer.is_empty() {
            m.insert("Referer".into(), json!(referer));
        }
        m.insert("Upgrade-Insecure-Requests".into(), json!("1"));
        m
    }

    /// Form-POST navigation (9 headers): base + Referer + UIR + Content-Type +
    /// Origin — Chrome's urlencoded form-submission request shape.
    pub fn post_headers(
        &self,
        referer: &str,
        origin: &str,
    ) -> serde_json::Map<String, serde_json::Value> {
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

    // -----------------------------------------------------------------------
    // Ordered accessors.
    //
    // `serde_json::Map` is a `BTreeMap` in this workspace (serde_json is built
    // without `preserve_order` — verified: no `indexmap` in Cargo.lock), so the
    // map-returning accessors above always serialise ALPHABETICALLY. Chrome
    // does not: subresource requests are reported in a non-alphabetical order.
    // The ordered accessors keep Chrome's real order available so the wire
    // bytes are correct today and the report order is a one-line fix when
    // `preserve_order` lands workspace-wide.
    // -----------------------------------------------------------------------

    /// Document navigation headers in Chrome's CDP **report** order.
    pub fn document_headers_ordered(&self) -> Vec<(String, String)> {
        vec![
            ("Accept-Language".into(), self.accept_language.clone()),
            ("Upgrade-Insecure-Requests".into(), "1".into()),
            ("User-Agent".into(), self.user_agent.clone()),
            ("sec-ch-ua".into(), self.sec_ch_ua.clone()),
            ("sec-ch-ua-mobile".into(), self.sec_ch_ua_mobile.clone()),
            ("sec-ch-ua-platform".into(), self.sec_ch_ua_platform.clone()),
        ]
    }

    /// Document navigation headers in Chrome's **wire** order.
    pub fn document_headers_wire_ordered(&self) -> Vec<(String, String)> {
        vec![
            ("sec-ch-ua".into(), self.sec_ch_ua.clone()),
            ("sec-ch-ua-mobile".into(), self.sec_ch_ua_mobile.clone()),
            ("sec-ch-ua-platform".into(), self.sec_ch_ua_platform.clone()),
            ("Accept-Language".into(), self.accept_language.clone()),
            ("Upgrade-Insecure-Requests".into(), "1".into()),
            ("User-Agent".into(), self.user_agent.clone()),
        ]
    }

    /// Subresource headers in Chrome's CDP **report** order (`Referer` second).
    pub fn subresource_headers_ordered(&self, referer: &str) -> Vec<(String, String)> {
        let mut v = vec![("sec-ch-ua-platform".into(), self.sec_ch_ua_platform.clone())];
        if !referer.is_empty() {
            v.push(("Referer".into(), referer.to_string()));
        }
        v.extend([
            ("Accept-Language".into(), self.accept_language.clone()),
            ("sec-ch-ua".into(), self.sec_ch_ua.clone()),
            ("User-Agent".into(), self.user_agent.clone()),
            ("sec-ch-ua-mobile".into(), self.sec_ch_ua_mobile.clone()),
        ]);
        v
    }

    /// Subresource headers in Chrome's **wire** order (`Referer` last).
    pub fn subresource_headers_wire_ordered(&self, referer: &str) -> Vec<(String, String)> {
        let mut v = vec![
            ("sec-ch-ua-platform".into(), self.sec_ch_ua_platform.clone()),
            ("Accept-Language".into(), self.accept_language.clone()),
            ("sec-ch-ua".into(), self.sec_ch_ua.clone()),
            ("User-Agent".into(), self.user_agent.clone()),
            ("sec-ch-ua-mobile".into(), self.sec_ch_ua_mobile.clone()),
        ];
        if !referer.is_empty() {
            v.push(("Referer".into(), referer.to_string()));
        }
        v
    }

    /// Form-POST headers in Chrome's CDP **report** order (alphabetical).
    pub fn post_headers_ordered(&self, referer: &str, origin: &str) -> Vec<(String, String)> {
        let mut v = vec![
            ("Accept-Language".into(), self.accept_language.clone()),
            (
                "Content-Type".into(),
                "application/x-www-form-urlencoded".into(),
            ),
        ];
        if !origin.is_empty() {
            v.push(("Origin".into(), origin.to_string()));
        }
        if !referer.is_empty() {
            v.push(("Referer".into(), referer.to_string()));
        }
        v.extend([
            ("Upgrade-Insecure-Requests".into(), "1".into()),
            ("User-Agent".into(), self.user_agent.clone()),
            ("sec-ch-ua".into(), self.sec_ch_ua.clone()),
            ("sec-ch-ua-mobile".into(), self.sec_ch_ua_mobile.clone()),
            ("sec-ch-ua-platform".into(), self.sec_ch_ua_platform.clone()),
        ]);
        v
    }

    /// Form-POST headers in Chrome's **wire** order.
    pub fn post_headers_wire_ordered(&self, referer: &str, origin: &str) -> Vec<(String, String)> {
        let mut v = vec![
            ("sec-ch-ua".into(), self.sec_ch_ua.clone()),
            ("sec-ch-ua-mobile".into(), self.sec_ch_ua_mobile.clone()),
            ("sec-ch-ua-platform".into(), self.sec_ch_ua_platform.clone()),
            ("Accept-Language".into(), self.accept_language.clone()),
        ];
        if !origin.is_empty() {
            v.push(("Origin".into(), origin.to_string()));
        }
        v.push((
            "Content-Type".into(),
            "application/x-www-form-urlencoded".into(),
        ));
        v.push(("Upgrade-Insecure-Requests".into(), "1".into()));
        v.push(("User-Agent".into(), self.user_agent.clone()));
        if !referer.is_empty() {
            v.push(("Referer".into(), referer.to_string()));
        }
        v
    }

    /// Redirect follow-up headers in Chrome's **wire** order.
    ///
    /// KYVELIX-W119A: a captured quirk. When Chrome follows a redirect it
    /// REWRITES the request head, moving the `sec-ch-ua*` client hints to the
    /// END (after `sec-fetch-dest`) while the CDP report order stays the
    /// document order. `net`'s [`crate::client::redirect_request`] clones the
    /// previous head verbatim — it is protocol-generic and deliberately
    /// order-agnostic — so the wire builder that owns the persona order must
    /// re-apply this on every hop. Recorded in
    /// `tests/fixtures/request-will-be-sent/wire-order.json` (`redirect-followup`).
    pub fn redirect_followup_headers_wire_ordered(&self) -> Vec<(String, String)> {
        vec![
            ("Accept-Language".into(), self.accept_language.clone()),
            ("Upgrade-Insecure-Requests".into(), "1".into()),
            ("User-Agent".into(), self.user_agent.clone()),
            ("sec-ch-ua".into(), self.sec_ch_ua.clone()),
            ("sec-ch-ua-mobile".into(), self.sec_ch_ua_mobile.clone()),
            ("sec-ch-ua-platform".into(), self.sec_ch_ua_platform.clone()),
        ]
    }
}

/// Chrome's `Accept-Language` serialisation.
///
/// KYVELIX-W119A fix: a single-locale persona (`navigator.languages == ["en-US"]`)
/// still makes Chrome send `en-US,en;q=0.9` — the base subtag is appended at
/// q=0.9. Emitting the bare `en-US` diverged from Chrome on every request.
fn accept_language(languages: &[String]) -> String {
    if languages.is_empty() {
        return "en-US,en;q=0.9".to_string();
    }
    let first = &languages[0];
    let base = first
        .split('-')
        .next()
        .unwrap_or(first.as_str())
        .to_string();
    let mut parts = vec![first.clone()];
    if base != *first && !languages.iter().any(|l| *l == base) {
        parts.push(format!("{};q=0.9", base));
    }
    for l in &languages[1..] {
        parts.push(format!("{};q=0.9", l));
    }
    parts.join(",")
}

/// Request-side facts for one `Network.requestWillBeSent` event.
#[derive(Debug, Clone)]
pub struct RequestReport {
    pub request_id: String,
    pub loader_id: String,
    pub frame_id: String,
    pub document_url: String,
    pub url: String,
    pub method: String,
    /// CDP resource type: "Document", "Stylesheet", "Script", "Image",
    /// "Fetch", "XHR", "WebSocket", "Other", ...
    pub resource_type: String,
    pub headers: serde_json::Map<String, serde_json::Value>,
    pub initiator: serde_json::Value,
    pub has_user_gesture: bool,
    /// Request body for form POSTs (Chrome reports `postData` + `hasPostData`
    /// + `postDataEntries`).
    pub post_data: Option<String>,
}

/// Response-side facts Chrome embeds in `requestWillBeSent.redirectResponse`
/// (and `Network.responseReceived`).
#[derive(Debug, Clone)]
pub struct ResponseFacts {
    pub url: String,
    pub status: u16,
    pub status_text: String,
    pub headers: serde_json::Map<String, serde_json::Value>,
    /// MIME type WITHOUT the charset parameter ("text/html").
    pub mime_type: String,
    /// The `charset` parameter ("utf-8"); Chrome always reports one.
    pub charset: String,
    /// Bytes actually read off the wire. For a redirect response Chrome counts
    /// the response HEAD block only — the body is never read because the
    /// loader follows the Location immediately (verified: the fixture server's
    /// 302 head is 199 bytes + the CRLFCRLF terminator = 203).
    pub encoded_data_length: i64,
    /// Monotonic seconds (Chrome's `MonotonicTime`) at which the request was
    /// sent. Reported as `timing.requestTime`.
    pub request_time: f64,
    /// Chrome's `responseTime` unit: MILLISECONDS since the Unix epoch
    /// (`base::Time::ToJsTime()`). Chrome is internally inconsistent here —
    /// `wallTime` on the same event is in SECONDS — and the engine must
    /// reproduce the inconsistency, not "fix" it (verified: fixture
    /// `wallTime` 1795769309.864183 vs `responseTime` 1795769309865.785).
    pub response_time: f64,
    /// "http/1.1", "h2", "h3", ...
    pub protocol: String,
    /// "secure" for https AND for http on loopback (Chrome treats localhost as
    /// a secure context).
    pub security_state: String,
    pub connection_reused: bool,
    pub connection_id: u64,
    pub remote_ip: String,
    pub remote_port: u16,
}

impl ResponseFacts {
    /// Build the response-side facts from a parsed response.
    ///
    /// KYVELIX-W119A: the counterpart of [`CdpResponse::from_response`] for the
    /// full 19-key response object that `redirectResponse` and
    /// `Network.responseReceived` share. Everything Chrome derives from the
    /// response itself is derived here — the `mimeType`/`charset` split, the
    /// head-only `encodedDataLength` of a redirect, the `secure` state of a
    /// loopback origin — so the `cdp` crate can migrate off its own divergent
    /// copy onto this one.
    ///
    /// `protocol` is fixed to `http/1.1` (as in [`CdpResponse::from_response`]);
    /// the h2/h3 callers overwrite the field with the negotiated ALPN protocol.
    pub fn from_response(
        r: &Response,
        url: &str,
        connection_reused: bool,
        connection_id: u64,
        remote_ip: &str,
        remote_port: u16,
    ) -> Self {
        let ct = r.header("Content-Type").unwrap_or("");
        let mime_type = ct
            .split(';')
            .next()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or("text/plain")
            .to_string();
        // Chrome always reports a charset; `utf-8` is its default for text/*.
        let charset = ct
            .split(';')
            .skip(1)
            .filter_map(|p| p.trim().strip_prefix("charset="))
            .next()
            .unwrap_or("utf-8")
            .to_string();
        let security_state = Url::parse(url)
            .map(|u| chrome_security_state(&u).to_string())
            .unwrap_or_else(|_| "insecure".to_string());
        Self {
            url: url.to_string(),
            status: r.status,
            status_text: r.reason.clone(),
            headers: headers_to_json(&r.headers),
            mime_type,
            charset,
            encoded_data_length: chrome_encoded_data_length(r, r.is_redirect()),
            request_time: monotonic_time(),
            response_time: now_response_time(),
            protocol: "http/1.1".into(),
            security_state,
            connection_reused,
            connection_id,
            remote_ip: remote_ip.to_string(),
            remote_port,
        }
    }
}

/// The 18-key `MonotonicTime` timing object Chrome attaches to responses.
/// Values are ms-since-`requestTime`; `-1` means "not applicable".
///
/// KYVELIX-W119A: Chrome's CDP JSON writer emits doubles in shortest form, so
/// the sentinel values land on the wire as the INTEGERS `-1` and `0` rather
/// than `-1.0` / `0.0` — verified on every captured fixture
/// (`tests/fixtures/request-will-be-sent/redirect-chain.json`). Emitting floats
/// here made the payload byte-differ from Chrome on 15 of the 19 timing keys.
pub fn chrome_timing(request_time: f64) -> serde_json::Value {
    json!({
        "requestTime": request_time,
        "proxyStart": -1, "proxyEnd": -1,
        "dnsStart": -1, "dnsEnd": -1,
        "connectStart": -1, "connectEnd": -1,
        "sslStart": -1, "sslEnd": -1,
        "workerStart": -1, "workerReady": -1,
        "workerFetchStart": -1, "workerRespondWithSettled": -1,
        "sendStart": 0, "sendEnd": 0,
        "pushStart": 0, "pushEnd": 0,
        "receiveHeadersStart": 0, "receiveHeadersEnd": 0,
    })
}

/// The response object shared by `redirectResponse` and `responseReceived`.
pub fn chrome_response_object(r: &ResponseFacts) -> serde_json::Value {
    json!({
        "url": r.url,
        "status": r.status,
        "statusText": r.status_text,
        "headers": r.headers,
        "mimeType": r.mime_type,
        "charset": r.charset,
        "connectionReused": r.connection_reused,
        "connectionId": r.connection_id,
        "remoteIPAddress": r.remote_ip,
        "remotePort": r.remote_port,
        "fromDiskCache": false,
        "fromServiceWorker": false,
        "fromPrefetchCache": false,
        "encodedDataLength": r.encoded_data_length,
        "timing": chrome_timing(r.request_time),
        "responseTime": r.response_time,
        "protocol": r.protocol,
        "alternateProtocolUsage": "unspecifiedReason",
        "securityState": r.security_state,
    })
}

/// `Network.requestWillBeSent` — Chrome 131's full field set.
pub fn build_request_will_be_sent(
    r: &RequestReport,
    timestamp: Timestamp,
    wall_time: Timestamp,
    redirect_response: Option<&serde_json::Value>,
) -> serde_json::Value {
    let mut request = json!({
        "url": r.url,
        "method": r.method,
        "headers": r.headers,
        "mixedContentType": "none",
        "initialPriority": initial_priority(&r.resource_type),
        "referrerPolicy": "strict-origin-when-cross-origin",
        "isSameSite": true,
    });
    if let Some(pd) = &r.post_data {
        request["postData"] = json!(pd);
        request["hasPostData"] = json!(true);
        request["postDataEntries"] = json!([{
            "bytes": crate::proxy::base64_encode(pd.as_bytes()),
        }]);
    }
    let mut params = json!({
        "requestId": r.request_id,
        "loaderId": r.loader_id,
        "documentURL": r.document_url,
        "request": request,
        "timestamp": timestamp,
        "wallTime": wall_time,
        "initiator": r.initiator,
        // Chrome sets this iff it also emitted `requestWillBeSentExtraInfo`
        // for the request, which it does for every redirect follow-up (and
        // never for an origin request) — verified on both hops of the
        // redirect-chain fixture.
        "redirectHasExtraInfo": redirect_response.is_some(),
        "type": r.resource_type,
        "frameId": r.frame_id,
        "hasUserGesture": r.has_user_gesture,
    });
    if let Some(rr) = redirect_response {
        params["redirectResponse"] = rr.clone();
    }
    params
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headers::Headers;
    use url::Url;

    #[test]
    fn request_event_serializes_camel_case() {
        let req = Request::get(Url::parse("http://example.com/x").unwrap());
        let ev = RequestWillBeSent {
            request_id: "1".into(),
            loader_id: "L".into(),
            document_url: "http://example.com/".into(),
            request: CdpRequest::from(&req),
            timestamp: 1.0,
            wall_time: 1.0,
            redirect_response: None,
        };
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["requestId"], "1");
        assert_eq!(v["request"]["method"], "GET");
        assert!(v.get("redirectResponse").is_none());
    }

    #[test]
    fn response_event_fields() {
        let mut headers = Headers::new();
        headers.append("Content-Type", "text/html; charset=utf-8");
        let r = Response {
            status: 200,
            reason: "OK".into(),
            http_minor: 1,
            headers,
            body: b"<html>".to_vec(),
            keep_alive: true,
        };
        let c = CdpResponse::from_response(&r, "http://example.com/");
        assert_eq!(c.mime_type, "text/html");
        assert_eq!(c.status, 200);
        // KYVELIX-W119A: Chrome preserves the wire casing of header names.
        assert_eq!(c.headers["Content-Type"], "text/html; charset=utf-8");
    }

    #[test]
    fn encoded_data_length_is_chromes_head_plus_body() {
        // The fixture server's 302 head: 199 bytes + the CRLFCRLF terminator.
        let mut h = Headers::new();
        h.append("Content-Type", "text/html; charset=utf-8");
        h.append("Location", "/w119a/redirect-mid.html");
        h.append("Content-Length", "133");
        h.append("Date", "Thu, 01 Jan 2026 00:00:00 GMT");
        h.append("Connection", "keep-alive");
        h.append("Keep-Alive", "timeout=5");
        let r = Response {
            status: 302,
            reason: "Found".into(),
            http_minor: 1,
            headers: h,
            body: vec![0u8; 133],
            keep_alive: true,
        };
        assert_eq!(chrome_encoded_data_length(&r, true), 203);
        assert_eq!(chrome_encoded_data_length(&r, false), 203 + 133);
        // `from_response` applies the redirect rule itself.
        assert_eq!(
            CdpResponse::from_response(&r, "http://x/").encoded_data_length,
            203
        );
    }

    // -----------------------------------------------------------------------
    // KYVELIX-W119A — Chrome 131 requestWillBeSent parity unit tests.
    // The field-by-field fixture comparison lives in
    // tests/request_will_be_sent_parity.rs; these pin the rules the builder
    // applies on its own.
    // -----------------------------------------------------------------------

    #[test]
    fn initial_priority_matches_chrome131() {
        // Verified against crates/net/tests/fixtures/request-will-be-sent/.
        assert_eq!(initial_priority("Document"), "VeryHigh");
        assert_eq!(initial_priority("Stylesheet"), "VeryHigh");
        assert_eq!(initial_priority("Script"), "High");
        assert_eq!(initial_priority("Fetch"), "High");
        assert_eq!(initial_priority("XHR"), "High");
        assert_eq!(initial_priority("Other"), "High");
        assert_eq!(initial_priority("Image"), "Low");
    }

    #[test]
    fn accept_language_appends_base_subtag() {
        // A single-locale persona still yields Chrome's two-entry header.
        assert_eq!(accept_language(&["en-US".to_string()]), "en-US,en;q=0.9");
        assert_eq!(accept_language(&[]), "en-US,en;q=0.9");
        // A language that IS its own base subtag is not duplicated.
        assert_eq!(accept_language(&["en".to_string()]), "en");
        assert_eq!(accept_language(&["de-DE".to_string()]), "de-DE,de;q=0.9");
    }

    #[test]
    fn persona_header_key_sets_match_chrome() {
        let p = kyvelix_fp::persona::Persona::from_profile(
            kyvelix_fp::persona::PersonaProfile::Chrome131HeadlessLinux,
            1,
        );
        let ph = PersonaHeaders::from_persona(&p);
        let doc = ph.document_headers();
        let mut doc_keys: Vec<&str> = doc.keys().map(|s| s.as_str()).collect();
        doc_keys.sort();
        assert_eq!(
            doc_keys,
            [
                "Accept-Language",
                "Upgrade-Insecure-Requests",
                "User-Agent",
                "sec-ch-ua",
                "sec-ch-ua-mobile",
                "sec-ch-ua-platform",
            ]
        );
        assert_eq!(doc["Accept-Language"], "en-US,en;q=0.9");
        assert_eq!(
            doc["sec-ch-ua"],
            "\"Chromium\";v=\"131\", \"Not_A Brand\";v=\"24\""
        );
        assert_eq!(doc["sec-ch-ua-platform"], "\"Linux\"");
        assert_eq!(doc["sec-ch-ua-mobile"], "?0");

        let sub = ph.subresource_headers("http://127.0.0.1:9519/w119a/x.html");
        assert!(sub.get("Upgrade-Insecure-Requests").is_none());
        assert_eq!(sub["Referer"], "http://127.0.0.1:9519/w119a/x.html");

        let post = ph.post_headers(
            "http://127.0.0.1:9519/w119a/f.html",
            "http://127.0.0.1:9519",
        );
        assert_eq!(post["Content-Type"], "application/x-www-form-urlencoded");
        assert_eq!(post["Origin"], "http://127.0.0.1:9519");
        assert_eq!(post["Upgrade-Insecure-Requests"], "1");
    }

    /// Chrome's CDP report order and wire order are BOTH captured, and they
    /// differ. These pin the engine's ordered accessors against the captured
    /// fixtures; the fixture-level replay lives in
    /// `tests/request_will_be_sent_parity.rs`.
    #[test]
    fn persona_header_orders_match_chrome131() {
        let p = kyvelix_fp::persona::Persona::from_profile(
            kyvelix_fp::persona::PersonaProfile::Chrome131HeadlessLinux,
            1,
        );
        let ph = PersonaHeaders::from_persona(&p);
        fn names(v: &[(String, String)]) -> Vec<&str> {
            v.iter().map(|(n, _)| n.as_str()).collect()
        }

        // Document navigation: the CDP report is alphabetical, the wire is not.
        assert_eq!(
            names(&ph.document_headers_ordered()),
            [
                "Accept-Language",
                "Upgrade-Insecure-Requests",
                "User-Agent",
                "sec-ch-ua",
                "sec-ch-ua-mobile",
                "sec-ch-ua-platform",
            ]
        );
        assert_eq!(
            names(&ph.document_headers_wire_ordered()),
            [
                "sec-ch-ua",
                "sec-ch-ua-mobile",
                "sec-ch-ua-platform",
                "Accept-Language",
                "Upgrade-Insecure-Requests",
                "User-Agent",
            ]
        );

        // Subresource: Chrome reports `Referer` second but writes it last.
        assert_eq!(
            names(&ph.subresource_headers_ordered("http://x/y")),
            [
                "sec-ch-ua-platform",
                "Referer",
                "Accept-Language",
                "sec-ch-ua",
                "User-Agent",
                "sec-ch-ua-mobile",
            ]
        );
        assert_eq!(
            names(&ph.subresource_headers_wire_ordered("http://x/y")),
            [
                "sec-ch-ua-platform",
                "Accept-Language",
                "sec-ch-ua",
                "User-Agent",
                "sec-ch-ua-mobile",
                "Referer",
            ]
        );

        // Form POST: alphabetical report order, `Origin`/`Content-Type` in the
        // middle of the wire order.
        assert_eq!(
            names(&ph.post_headers_ordered("http://x/y", "http://x")),
            [
                "Accept-Language",
                "Content-Type",
                "Origin",
                "Referer",
                "Upgrade-Insecure-Requests",
                "User-Agent",
                "sec-ch-ua",
                "sec-ch-ua-mobile",
                "sec-ch-ua-platform",
            ]
        );
        assert_eq!(
            names(&ph.post_headers_wire_ordered("http://x/y", "http://x")),
            [
                "sec-ch-ua",
                "sec-ch-ua-mobile",
                "sec-ch-ua-platform",
                "Accept-Language",
                "Origin",
                "Content-Type",
                "Upgrade-Insecure-Requests",
                "User-Agent",
                "Referer",
            ]
        );

        // No Referer when there is none to send.
        assert_eq!(ph.subresource_headers_ordered("").len(), 5);
        assert_eq!(ph.subresource_headers_wire_ordered("").len(), 5);
    }

    fn sample_report() -> RequestReport {
        RequestReport {
            request_id: "A".into(),
            loader_id: "A".into(),
            frame_id: "F".into(),
            document_url: "http://127.0.0.1:9519/w119a/simple.html".into(),
            url: "http://127.0.0.1:9519/w119a/simple.html".into(),
            method: "GET".into(),
            resource_type: "Document".into(),
            headers: serde_json::Map::new(),
            initiator: json!({"type": "other"}),
            has_user_gesture: false,
            post_data: None,
        }
    }

    #[test]
    fn request_will_be_sent_field_set() {
        let ev = build_request_will_be_sent(&sample_report(), 1.0, 2.0, None);
        let mut keys: Vec<&str> = ev.as_object().unwrap().keys().map(|s| s.as_str()).collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "documentURL",
                "frameId",
                "hasUserGesture",
                "initiator",
                "loaderId",
                "redirectHasExtraInfo",
                "request",
                "requestId",
                "timestamp",
                "type",
                "wallTime",
            ]
        );
        // Chrome 131 emits no `networkId` on requestWillBeSent.
        assert!(ev.get("networkId").is_none());
        assert!(ev.get("redirectResponse").is_none());
        let req = &ev["request"];
        assert_eq!(req["mixedContentType"], "none");
        assert_eq!(req["initialPriority"], "VeryHigh");
        assert_eq!(req["referrerPolicy"], "strict-origin-when-cross-origin");
        assert_eq!(req["isSameSite"], true);
        assert_eq!(req["method"], "GET");
        assert_eq!(ev["redirectHasExtraInfo"], false);
        assert_eq!(ev["hasUserGesture"], false);
        assert_eq!(ev["initiator"]["type"], "other");
    }

    #[test]
    fn request_will_be_sent_post_data_entries() {
        let mut r = sample_report();
        r.resource_type = "Document".into();
        r.method = "POST".into();
        r.post_data = Some("field=value".into());
        let ev = build_request_will_be_sent(&r, 1.0, 2.0, None);
        assert_eq!(ev["request"]["postData"], "field=value");
        assert_eq!(ev["request"]["hasPostData"], true);
        assert_eq!(
            ev["request"]["postDataEntries"][0]["bytes"],
            "ZmllbGQ9dmFsdWU="
        );
    }

    #[test]
    fn request_will_be_sent_redirect_response_attached() {
        let facts = ResponseFacts {
            url: "http://127.0.0.1:9519/w119a/redirect-start.html".into(),
            status: 302,
            status_text: "Found".into(),
            headers: serde_json::Map::new(),
            mime_type: "text/html".into(),
            charset: "utf-8".into(),
            encoded_data_length: 203,
            request_time: 5.0,
            response_time: 1_795_769_309_865.785,
            protocol: "http/1.1".into(),
            security_state: "secure".into(),
            connection_reused: true,
            connection_id: 78,
            remote_ip: "127.0.0.1".into(),
            remote_port: 9519,
        };
        let resp = chrome_response_object(&facts);
        let mut keys: Vec<&str> = resp
            .as_object()
            .unwrap()
            .keys()
            .map(|s| s.as_str())
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "alternateProtocolUsage",
                "charset",
                "connectionId",
                "connectionReused",
                "encodedDataLength",
                "fromDiskCache",
                "fromPrefetchCache",
                "fromServiceWorker",
                "headers",
                "mimeType",
                "protocol",
                "remoteIPAddress",
                "remotePort",
                "responseTime",
                "securityState",
                "status",
                "statusText",
                "timing",
                "url",
            ]
        );
        assert_eq!(resp["mimeType"], "text/html");
        assert_eq!(resp["charset"], "utf-8");
        assert_eq!(resp["statusText"], "Found");
        assert_eq!(resp["securityState"], "secure");
        // chrome_timing has Chrome's 19 keys (18 timing fields + requestTime).
        assert_eq!(resp["timing"].as_object().unwrap().len(), 19);
        // KYVELIX-W119A: `responseTime` is epoch MILLISECONDS while `wallTime`
        // is epoch SECONDS — Chrome's own inconsistency, reproduced.
        assert_eq!(resp["responseTime"], 1_795_769_309_865.785);
        // The sentinels serialize as the integers `-1` / `0`, not `-1.0` / `0.0`.
        for k in [
            "proxyStart",
            "proxyEnd",
            "dnsStart",
            "dnsEnd",
            "connectStart",
            "connectEnd",
            "sslStart",
            "sslEnd",
            "workerStart",
            "workerReady",
            "workerFetchStart",
            "workerRespondWithSettled",
        ] {
            assert_eq!(
                serde_json::to_string(&resp["timing"][k]).unwrap(),
                "-1",
                "{k}"
            );
        }
        for k in ["pushStart", "pushEnd"] {
            assert_eq!(
                serde_json::to_string(&resp["timing"][k]).unwrap(),
                "0",
                "{k}"
            );
        }

        let ev = build_request_will_be_sent(&sample_report(), 1.0, 2.0, Some(&resp));
        assert_eq!(ev["redirectResponse"]["status"], 302);
        assert_eq!(ev["redirectResponse"]["encodedDataLength"], 203);
    }
}
