//! KYVELIX-W119A: `Network.requestWillBeSent` byte-parity replay.
//!
//! Permanent M4 gate. Every case drives a real request through `net::Client`
//! against a local fixture server and rebuilds the `Network.requestWillBeSent`
//! payload with `net::cdp_types`, then compares it field-by-field against the
//! Chrome-for-Testing 131.0.6778.33 captures in
//! `tests/fixtures/request-will-be-sent/`.
//!
//! Deterministic fields (url, method, header CONTENT, postData, per-type
//! initialPriority, referrerPolicy, isSameSite, mixedContentType, initiator,
//! redirectResponse's response-derived facts, ...) must be byte-equal.
//!
//! KYVELIX-WKA33: the captured `User-Agent` value in these fixtures was
//! re-measured and corrected to Chrome 131's **reduced** UA
//! (`Chrome/131.0.0.0`). Measured on Chrome-for-Testing 131.0.6778.204 on this
//! host, four surfaces agree on the reduced string: the raw wire header (seen
//! by the fixture server), CDP
//! `Network.requestWillBeSent.request.headers["User-Agent"]`,
//! `Browser.getVersion().userAgent`, and `navigator.userAgent` /
//! `navigator.appVersion`. The previous `Chrome/131.0.6778.33` value was the
//! pre-reduction UA shape and is not what Chrome 131 sends.
//! Non-deterministic fields (requestId/loaderId/frameId, timestamp/wallTime,
//! connectionId/connectionReused, the measured `timing` values, responseTime)
//! are normalised away before the diff — they cannot be byte-equal across
//! captures and are pinned by the unit tests in `src/cdp_types.rs` instead.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

use kyvelix_fp::persona::{Persona, PersonaProfile};
use net::cdp_types::{self, PersonaHeaders, RequestReport, ResponseFacts};
use net::client::{Client, ClientConfig};
use net::h1::Request;
use serde_json::{json, Value};
use url::Url;

const FIXTURES: &str = "tests/fixtures/request-will-be-sent";
const CAPTURED_ADDR: &str = "127.0.0.1:9519";

// ---------------------------------------------------------------------------
// Fixture server: serves the exact bytes the captured pages returned so the
// engine's response-derived facts (encodedDataLength, header casing, the
// redirectResponse object) reproduce Chrome's numbers.
// ---------------------------------------------------------------------------

fn start_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let addr = listener.local_addr().expect("local addr");
    thread::spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(s) => {
                    s.set_read_timeout(Some(Duration::from_secs(10))).ok();
                    thread::spawn(move || serve_conn(s));
                }
                Err(_) => break,
            }
        }
    });
    addr
}

fn serve_conn(mut s: TcpStream) {
    loop {
        match read_request(&mut s) {
            Ok(Some((method, path, body))) => {
                let (status, reason, headers, resp_body) = route(&method, &path, &body);
                write_response(&mut s, status, &reason, &headers, &resp_body);
            }
            _ => break,
        }
    }
}

/// Read one request head + body off a keep-alive connection.
fn read_request(s: &mut TcpStream) -> std::io::Result<Option<(String, String, Vec<u8>)>> {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(pos) = find(&buf, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).into_owned();
            let mut lines = head.lines();
            let request_line = lines.next().unwrap_or_default();
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or("GET").to_string();
            let path = parts.next().unwrap_or("/").to_string();
            let mut content_length = 0usize;
            for line in lines {
                if let Some(colon) = line.find(':') {
                    let name = line[..colon].trim();
                    let value = line[colon + 1..].trim();
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.parse().unwrap_or(0);
                    }
                }
            }
            let mut body = buf[pos + 4..].to_vec();
            while body.len() < content_length {
                let n = s.read(&mut tmp)?;
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&tmp[..n]);
            }
            body.truncate(content_length);
            return Ok(Some((method, path, body)));
        }
        let n = s.read(&mut tmp)?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 256 * 1024 {
            return Ok(None);
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The 302 head the fixture server emitted, byte-for-byte (Chrome reported
/// `encodedDataLength: 203` for it — the head block only, body never read).
fn redirect_302(location: &str, content_length: usize) -> (u16, String, Vec<(String, String)>, Vec<u8>) {
    let headers = vec![
        ("Connection".to_string(), "keep-alive".to_string()),
        ("Content-Length".to_string(), content_length.to_string()),
        ("Content-Type".to_string(), "text/html; charset=utf-8".to_string()),
        ("Date".to_string(), "Thu, 01 Jan 2026 00:00:00 GMT".to_string()),
        ("Keep-Alive".to_string(), "timeout=5".to_string()),
        ("Location".to_string(), location.to_string()),
    ];
    (302, "Found".to_string(), headers, vec![b'x'; content_length])
}

fn ok_200(content_type: &str, body: Vec<u8>) -> (u16, String, Vec<(String, String)>, Vec<u8>) {
    let headers = vec![
        ("Content-Type".to_string(), content_type.to_string()),
        ("Content-Length".to_string(), body.len().to_string()),
        ("Date".to_string(), "Thu, 01 Jan 2026 00:00:00 GMT".to_string()),
        ("Connection".to_string(), "keep-alive".to_string()),
    ];
    (200, "OK".to_string(), headers, body)
}

fn route(method: &str, path: &str, body: &[u8]) -> (u16, String, Vec<(String, String)>, Vec<u8>) {
    match path {
        "/w119a/redirect-start.html" => redirect_302("/w119a/redirect-mid.html", 133),
        "/w119a/redirect-mid.html" => redirect_302("/w119a/redirect-end.html", 131),
        "/w119a/echo" => {
            let _ = method;
            ok_200("text/plain; charset=utf-8", body.to_vec())
        }
        p if p.ends_with(".css") => ok_200("text/css; charset=utf-8", b"body{color:#000}".to_vec()),
        p if p.ends_with(".js") => {
            ok_200("application/javascript; charset=utf-8", b"//app".to_vec())
        }
        p if p.ends_with(".png") => ok_200("image/png", vec![0x89, b'P', b'N', b'G', 0, 1, 2, 3]),
        p if p.ends_with(".json") => ok_200("application/json", b"{\"ok\":true}".to_vec()),
        p if p.ends_with(".html") => ok_200("text/html; charset=utf-8", b"<!doctype html>".to_vec()),
        _ => ok_200("text/plain; charset=utf-8", b"not found".to_vec()),
    }
}

fn write_response(s: &mut TcpStream, status: u16, reason: &str, headers: &[(String, String)], body: &[u8]) {
    let mut out = format!("HTTP/1.1 {} {}\r\n", status, reason);
    for (n, v) in headers {
        out.push_str(n);
        out.push_str(": ");
        out.push_str(v);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    let _ = s.write_all(out.as_bytes());
    let _ = s.write_all(body);
    let _ = s.flush();
}

// ---------------------------------------------------------------------------
// Fixture loading + normalisation.
// ---------------------------------------------------------------------------

/// Load a fixture, rewriting the captured `127.0.0.1:9519` origin to the live
/// server's ephemeral port (URLs as strings, `remotePort` as the bare number).
fn fixture(name: &str, port: u16) -> Value {
    let raw = std::fs::read_to_string(format!("{}/{}.json", FIXTURES, name))
        .unwrap_or_else(|e| panic!("read fixture {name}: {e}"));
    let mut v: Value = serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {name}: {e}"));
    substitute_port(&mut v, port);
    v
}

fn substitute_port(v: &mut Value, port: u16) {
    match v {
        Value::String(s) => {
            if s.contains(CAPTURED_ADDR) {
                *s = s.replace(CAPTURED_ADDR, &format!("127.0.0.1:{}", port));
            }
        }
        Value::Number(n) => {
            if n.as_u64() == Some(9519) {
                *v = json!(port);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| substitute_port(x, port)),
        Value::Object(o) => o.iter_mut().for_each(|(_, x)| substitute_port(x, port)),
        _ => {}
    }
}

/// Strip the fields that cannot be byte-equal across captures. Both sides are
/// normalised identically before the diff.
fn normalize(mut ev: Value) -> Value {
    let obj = ev.as_object_mut().expect("event object");
    for k in ["requestId", "loaderId", "frameId", "timestamp", "wallTime"] {
        obj.remove(k);
    }
    if let Some(rr) = obj.get_mut("redirectResponse").and_then(|v| v.as_object_mut()) {
        for k in ["connectionId", "connectionReused", "responseTime"] {
            rr.remove(k);
        }
        // Keep the timing KEY SET, drop the measured values.
        if let Some(t) = rr.get_mut("timing").and_then(|v| v.as_object_mut()) {
            for (_, v) in t.iter_mut() {
                *v = json!("<timing>");
            }
        }
    }
    ev
}

/// Collect every leaf divergence between the expected (Chrome) and actual
/// (engine) payloads.
fn diff(exp: &Value, act: &Value, path: &str, out: &mut Vec<String>) {
    match (exp, act) {
        (Value::Object(e), Value::Object(a)) => {
            let mut ekeys: Vec<&String> = e.keys().collect();
            ekeys.sort();
            for k in &ekeys {
                let p = format!("{path}.{k}");
                match a.get(*k) {
                    Some(av) => diff(&e[*k], av, &p, out),
                    None => out.push(format!("{p}: MISSING in engine (Chrome has {:?})", e[*k])),
                }
            }
            let mut akeys: Vec<&String> = a.keys().collect();
            akeys.sort();
            for k in &akeys {
                if !e.contains_key(*k) {
                    out.push(format!("{path}.{k}: EXTRA in engine ({:?})", a[*k]));
                }
            }
        }
        (Value::Array(e), Value::Array(a)) => {
            if e.len() != a.len() {
                out.push(format!("{path}: array length {} != {}", e.len(), a.len()));
            } else {
                for (i, (ev, av)) in e.iter().zip(a.iter()).enumerate() {
                    diff(ev, av, &format!("{path}[{i}]"), out);
                }
            }
        }
        _ => {
            if exp != act {
                out.push(format!("{path}: Chrome={exp:?} engine={act:?}"));
            }
        }
    }
}

fn assert_parity(case: &str, index: usize, chrome: &Value, engine: &Value) {
    let exp = normalize(chrome.clone());
    let act = normalize(engine.clone());
    let mut diffs = Vec::new();
    diff(&exp, &act, "", &mut diffs);
    assert!(
        diffs.is_empty(),
        "[{case} event #{index}] {} divergence(s):\n{}",
        diffs.len(),
        diffs.join("\n")
    );
}

// ---------------------------------------------------------------------------
// Persona + report builders.
// ---------------------------------------------------------------------------

fn persona_headers() -> PersonaHeaders {
    let persona = Persona::from_profile(PersonaProfile::Chrome131HeadlessLinux, 1);
    PersonaHeaders::from_persona(&persona)
}

#[allow(clippy::too_many_arguments)]
fn report(
    url: &str,
    document_url: &str,
    method: &str,
    resource_type: &str,
    headers: serde_json::Map<String, Value>,
    initiator: Value,
    has_user_gesture: bool,
    post_data: Option<String>,
) -> RequestReport {
    RequestReport {
        request_id: "KYVELIX-W119A".into(),
        loader_id: "KYVELIX-W119A".into(),
        frame_id: "KYVELIX-W119A".into(),
        document_url: document_url.into(),
        url: url.into(),
        method: method.into(),
        resource_type: resource_type.into(),
        headers,
        initiator,
        has_user_gesture,
        post_data,
    }
}

fn event(r: &RequestReport, redirect_response: Option<&Value>) -> Value {
    cdp_types::build_request_will_be_sent(
        r,
        cdp_types::monotonic_time(),
        cdp_types::now_wall_time(),
        redirect_response,
    )
}

fn client() -> Client {
    Client::new(ClientConfig::default()).expect("client")
}

fn get(url: &str) -> Request {
    Request::get(Url::parse(url).expect("url"))
}

// ---------------------------------------------------------------------------
// Initiator shapes (captured verbatim from the fixtures).
// ---------------------------------------------------------------------------

fn other_initiator() -> Value {
    json!({ "type": "other" })
}

fn parser_initiator(doc: &str, line: u64, col: u64) -> Value {
    json!({ "type": "parser", "url": doc, "lineNumber": line, "columnNumber": col })
}

fn script_initiator(doc: &str, line: u64, col: u64) -> Value {
    json!({ "type": "script", "stack": { "callFrames": [{
        "functionName": "", "scriptId": "5", "url": doc,
        "lineNumber": line, "columnNumber": col,
    }]}})
}

fn click_initiator(doc: &str) -> Value {
    json!({ "type": "script", "stack": { "callFrames": [
        { "functionName": "", "scriptId": "5", "url": doc, "lineNumber": 11, "columnNumber": 2 },
        { "functionName": "", "scriptId": "6", "url": "", "lineNumber": 0, "columnNumber": 29 },
    ]}})
}

/// One request to replay: the payload facts plus the wire request that carries
/// them to the fixture server.
struct Spec {
    url: String,
    document_url: String,
    method: String,
    resource_type: String,
    /// The header object Chrome reports in the CDP event (persona key set).
    headers: serde_json::Map<String, Value>,
    /// The headers written on the wire (persona wire order).
    wire_headers: Vec<(String, String)>,
    initiator: Value,
    has_user_gesture: bool,
    post_data: Option<String>,
    body: Vec<u8>,
}

/// Drive every spec through a real `net::Client`, rebuild each
/// `requestWillBeSent`, and diff the whole sequence against the fixture.
fn replay(case: &str, port: u16, specs: &[Spec]) {
    let fx = fixture(case, port);
    let mut c = client();
    let mut engine_events = Vec::with_capacity(specs.len());
    for spec in specs {
        let mut req = get(&spec.url);
        req.method = spec.method.clone();
        req.body = spec.body.clone();
        for (n, v) in &spec.wire_headers {
            req.headers.append(n.clone(), v.clone());
        }
        c.fetch_once(&req)
            .unwrap_or_else(|e| panic!("[{case}] fetch {} failed: {e}", spec.url));
        let r = report(
            &spec.url,
            &spec.document_url,
            &spec.method,
            &spec.resource_type,
            spec.headers.clone(),
            spec.initiator.clone(),
            spec.has_user_gesture,
            spec.post_data.clone(),
        );
        engine_events.push(event(&r, None));
    }
    let events = fx["events"].as_array().unwrap_or_else(|| panic!("[{case}] no events"));
    assert_eq!(events.len(), engine_events.len(), "[{case}] event count");
    for (i, (chrome, engine)) in events.iter().zip(engine_events.iter()).enumerate() {
        assert_parity(case, i, chrome, engine);
    }
}

fn doc_spec(ph: &PersonaHeaders, url: &str) -> Spec {
    Spec {
        url: url.into(),
        document_url: url.into(),
        method: "GET".into(),
        resource_type: "Document".into(),
        headers: ph.document_headers(),
        wire_headers: ph.document_headers_wire_ordered(),
        initiator: other_initiator(),
        has_user_gesture: false,
        post_data: None,
        body: Vec::new(),
    }
}

fn sub_spec(ph: &PersonaHeaders, url: &str, doc: &str, rtype: &str, initiator: Value) -> Spec {
    Spec {
        url: url.into(),
        document_url: doc.into(),
        method: "GET".into(),
        resource_type: rtype.into(),
        headers: ph.subresource_headers(doc),
        wire_headers: ph.subresource_headers_wire_ordered(doc),
        initiator,
        has_user_gesture: false,
        post_data: None,
        body: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Cases.
// ---------------------------------------------------------------------------

#[test]
fn navigation_parity() {
    let addr = start_server();
    let ph = persona_headers();
    let url = format!("http://127.0.0.1:{}/w119a/simple.html", addr.port());
    replay("navigation", addr.port(), &[doc_spec(&ph, &url)]);
}

#[test]
fn subresources_parity() {
    let addr = start_server();
    let port = addr.port();
    let ph = persona_headers();
    let base = format!("http://127.0.0.1:{port}/w119a");
    let doc = format!("{base}/subresources.html");
    let specs = vec![
        doc_spec(&ph, &doc),
        sub_spec(&ph, &format!("{base}/style.css"), &doc, "Stylesheet", parser_initiator(&doc, 7, 47)),
        sub_spec(&ph, &format!("{base}/app.js"), &doc, "Script", parser_initiator(&doc, 8, 28)),
        sub_spec(&ph, &format!("{base}/pixel.png"), &doc, "Image", parser_initiator(&doc, 9, 58)),
    ];
    replay("subresources", port, &specs);
}

#[test]
fn fetch_parity() {
    let addr = start_server();
    let port = addr.port();
    let ph = persona_headers();
    let base = format!("http://127.0.0.1:{port}/w119a");
    let doc = format!("{base}/fetch.html");
    let specs = vec![
        doc_spec(&ph, &doc),
        sub_spec(&ph, &format!("{base}/api/data.json"), &doc, "Fetch", script_initiator(&doc, 9, 0)),
    ];
    replay("fetch", port, &specs);
}

#[test]
fn xhr_parity() {
    let addr = start_server();
    let port = addr.port();
    let ph = persona_headers();
    let base = format!("http://127.0.0.1:{port}/w119a");
    let doc = format!("{base}/xhr.html");
    let specs = vec![
        doc_spec(&ph, &doc),
        sub_spec(&ph, &format!("{base}/api/data.json"), &doc, "XHR", script_initiator(&doc, 12, 2)),
    ];
    replay("xhr", port, &specs);
}

#[test]
fn click_fetch_parity() {
    let addr = start_server();
    let port = addr.port();
    let ph = persona_headers();
    let base = format!("http://127.0.0.1:{port}/w119a");
    let doc = format!("{base}/click-fetch.html");
    let mut fetch = sub_spec(&ph, &format!("{base}/api/data.json"), &doc, "Fetch", click_initiator(&doc));
    fetch.has_user_gesture = true;
    let specs = vec![doc_spec(&ph, &doc), fetch];
    replay("click-fetch", port, &specs);
}

#[test]
fn post_form_parity() {
    let addr = start_server();
    let port = addr.port();
    let ph = persona_headers();
    let base = format!("http://127.0.0.1:{port}/w119a");
    let doc = format!("{base}/post-form.html");
    let echo = format!("{base}/echo");
    let origin = format!("http://127.0.0.1:{port}");
    let post = Spec {
        url: echo.clone(),
        document_url: echo.clone(),
        method: "POST".into(),
        resource_type: "Document".into(),
        headers: ph.post_headers(&doc, &origin),
        wire_headers: ph.post_headers_wire_ordered(&doc, &origin),
        initiator: other_initiator(),
        has_user_gesture: false,
        post_data: Some("field=value".into()),
        body: b"field=value".to_vec(),
    };
    let specs = vec![doc_spec(&ph, &doc), post];
    replay("post-form", port, &specs);
}

#[test]
fn websocket_parity() {
    // Chrome emits NO requestWillBeSent for the WS handshake — only the
    // document navigation is in scope for this gate.
    let addr = start_server();
    let ph = persona_headers();
    let url = format!("http://127.0.0.1:{}/w119a/ws.html", addr.port());
    replay("websocket", addr.port(), &[doc_spec(&ph, &url)]);
}

#[test]
fn redirect_chain_parity() {
    let addr = start_server();
    let port = addr.port();
    let ph = persona_headers();
    let fx = fixture("redirect-chain", port);
    let start = format!("http://127.0.0.1:{port}/w119a/redirect-start.html");

    let mut c = client();
    let mut req = get(&start);
    for (n, v) in ph.document_headers_wire_ordered() {
        req.headers.append(n, v);
    }

    // Two 302 hops share one requestId/loaderId; each follow-up carries the
    // previous hop's response as `redirectResponse`.
    let mut engine_events = Vec::new();
    let mut redirect_response: Option<Value> = None;
    loop {
        let resp = c
            .fetch_once(&req)
            .unwrap_or_else(|e| panic!("[redirect-chain] fetch {}: {e}", req.url));
        let url = req.url.to_string();
        let r = report(&url, &url, "GET", "Document", ph.document_headers(), other_initiator(), false, None);
        engine_events.push(event(&r, redirect_response.as_ref()));

        if resp.is_redirect() && resp.header("Location").is_some() {
            let facts = ResponseFacts::from_response(&resp, &url, false, 1, "127.0.0.1", port);
            redirect_response = Some(cdp_types::chrome_response_object(&facts));
            req = net::client::redirect_request(&req, &resp).expect("redirect_request");
        } else {
            break;
        }
    }

    let events = fx["events"].as_array().unwrap();
    assert_eq!(events.len(), engine_events.len(), "[redirect-chain] event count");
    for (i, (chrome, engine)) in events.iter().zip(engine_events.iter()).enumerate() {
        assert_parity("redirect-chain", i, chrome, engine);
    }
}

#[test]
fn wire_order_parity() {
    // The WIRE order differs from the CDP report order; net's `*_wire_ordered`
    // accessors own the persona subset. Filter the captured full head down to
    // the persona headers and compare their relative order.
    let fx = fixture("wire-order", 9519);
    let ph = persona_headers();
    let persona_names: HashSet<&str> = [
        "User-Agent",
        "sec-ch-ua",
        "sec-ch-ua-mobile",
        "sec-ch-ua-platform",
        "Accept-Language",
        "Upgrade-Insecure-Requests",
        "Referer",
        "Content-Type",
        "Origin",
    ]
    .into_iter()
    .collect();

    for req in fx["requests"].as_array().unwrap() {
        let kind = req["kind"].as_str().unwrap();
        let wire: Vec<&str> = req["headers"].as_array().unwrap().iter().map(|h| h.as_str().unwrap()).collect();
        let expected: Vec<&str> = wire.iter().copied().filter(|h| persona_names.contains(h)).collect();
        let actual: Vec<String> = match kind {
            "document-navigation" => header_names(&ph.document_headers_wire_ordered()),
            "redirect-followup" => header_names(&ph.redirect_followup_headers_wire_ordered()),
            "subresource" => header_names(&ph.subresource_headers_wire_ordered("http://x/y")),
            "form-post" => header_names(&ph.post_headers_wire_ordered("http://x/y", "http://x")),
            other => panic!("unknown wire-order kind {other}"),
        };
        let actual_refs: Vec<&str> = actual.iter().map(|s| s.as_str()).collect();
        assert_eq!(expected, actual_refs, "wire order for {kind}");
    }
}

fn header_names(v: &[(String, String)]) -> Vec<String> {
    v.iter().map(|(n, _)| n.clone()).collect()
}