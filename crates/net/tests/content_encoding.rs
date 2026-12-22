//! KYVELIX-W175A: `Content-Encoding` decoding end-to-end through
//! `net::Client`, against a loopback fixture server that serves
//! PRE-COMPRESSED bodies.
//!
//! The engine used to hand the page whatever bytes the origin sent, so a
//! `Content-Encoding: gzip` response arrived as raw DEFLATE garbage (the
//! W170A gap; 13 WPT content-encoding cases failed on it). These tests pin
//! the whole loop: Chrome's `Accept-Encoding` goes out on the wire, the
//! response body comes back DECODED, the response headers stay as the origin
//! wrote them, and Chrome's `encodedDataLength` still counts the COMPRESSED
//! bytes that crossed the socket.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use net::cdp_types::chrome_encoded_data_length;
use net::client::{Client, ClientConfig};
use net::error::NetError;
use net::h1::Request;
use url::Url;

/// A payload that actually compresses (repetition), so "the encoded size is
/// smaller than the decoded size" is a meaningful assertion.
fn payload() -> Vec<u8> {
    let line = b"KYVELIX-W175A content-encoding fixture payload\n";
    line.repeat(64)
}

fn gzip_bytes(p: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(p).unwrap();
    e.finish().unwrap()
}

fn zlib_bytes(p: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(p).unwrap();
    e.finish().unwrap()
}

fn raw_deflate_bytes(p: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(p).unwrap();
    e.finish().unwrap()
}

fn brotli_bytes(p: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut w = brotli::CompressorWriter::new(&mut out, 4096, 4, 22);
    w.write_all(p).unwrap();
    drop(w);
    out
}

fn zstd_bytes(p: &[u8]) -> Vec<u8> {
    zstd::stream::encode_all(p, 3).unwrap()
}

/// One canned response: status line, headers, and the PRE-COMPRESSED body
/// exactly as an origin would put it on the wire.
struct Canned {
    status: &'static str,
    reason: &'static str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    /// Chunked framing instead of `Content-Length` (streaming origins).
    chunked: bool,
}

impl Canned {
    fn new(status: &'static str, reason: &'static str, encoding: &str, body: Vec<u8>) -> Self {
        Self {
            status,
            reason,
            headers: vec![
                ("Content-Type".into(), "text/plain; charset=utf-8".into()),
                ("Content-Encoding".into(), encoding.into()),
                ("Content-Length".into(), body.len().to_string()),
            ],
            body,
            chunked: false,
        }
    }

    fn to_bytes(&self) -> Vec<u8> {
        let mut out = format!("HTTP/1.1 {} {}\r\n", self.status, self.reason).into_bytes();
        let mut headers = self.headers.clone();
        if self.chunked {
            headers.push(("Transfer-Encoding".into(), "chunked".into()));
        } else {
            headers.push(("Connection".into(), "close".into()));
        }
        for (n, v) in &headers {
            out.extend_from_slice(format!("{n}: {v}\r\n").as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        if self.chunked {
            // One chunk carrying the whole body, then the last-chunk.
            out.extend_from_slice(format!("{:x}\r\n", self.body.len()).as_bytes());
            out.extend_from_slice(&self.body);
            out.extend_from_slice(b"\r\n0\r\n\r\n");
        } else {
            out.extend_from_slice(&self.body);
        }
        out
    }
}

/// What the fixture server saw on the wire, per request.
#[derive(Default)]
struct Seen {
    accept_encoding: Vec<Option<String>>,
    paths: Vec<String>,
    /// The raw request head, exactly as it arrived (for wire-order checks).
    heads: Vec<String>,
}

fn start_server(routes: Vec<(String, Canned)>) -> (std::net::SocketAddr, Arc<Mutex<Seen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let addr = listener.local_addr().expect("local addr");
    let routes = Arc::new(routes);
    let seen = Arc::new(Mutex::new(Seen::default()));
    let seen_thread = Arc::clone(&seen);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let (routes, seen) = (Arc::clone(&routes), Arc::clone(&seen_thread));
            thread::spawn(move || serve_one(stream.expect("accept"), routes, seen));
        }
    });
    (addr, seen)
}

fn serve_one(mut s: TcpStream, routes: Arc<Vec<(String, Canned)>>, seen: Arc<Mutex<Seen>>) {
    s.set_read_timeout(Some(std::time::Duration::from_secs(10))).ok();
    // Read the request head (bodies are not used by these routes).
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match s.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    let head = String::from_utf8_lossy(&buf).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default().to_string();
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/")
        .to_string();
    let accept_encoding = lines.find_map(|l| {
        let (n, v) = l.split_once(':')?;
        n.eq_ignore_ascii_case("accept-encoding")
            .then(|| v.trim().to_string())
    });
    if let Ok(mut seen) = seen.lock() {
        seen.accept_encoding.push(accept_encoding);
        seen.paths.push(path.clone());
        seen.heads.push(head);
    }
    let canned = routes
        .iter()
        .find(|(p, _)| *p == path)
        .map(|(_, c)| c)
        .unwrap_or_else(|| panic!("no route for {path}"));
    s.write_all(&canned.to_bytes()).ok();
    s.flush().ok();
}

/// The fixture set every test drives: one route per coding plus the failure
/// and policy cases.
fn fixture_routes() -> Vec<(String, Canned)> {
    let p = payload();
    let gz = gzip_bytes(&p);
    let br = brotli_bytes(&p);
    let zs = zstd_bytes(&p);
    let multi = brotli_bytes(&gzip_bytes(&p));
    vec![
        ("/gzip".into(), Canned::new("200", "OK", "gzip", gz)),
        ("/deflate".into(), Canned::new("200", "OK", "deflate", zlib_bytes(&p))),
        ("/raw-deflate".into(), Canned::new("200", "OK", "deflate", raw_deflate_bytes(&p))),
        ("/br".into(), Canned::new("200", "OK", "br", br)),
        ("/zstd".into(), Canned::new("200", "OK", "zstd", zs)),
        ("/multi".into(), Canned::new("200", "OK", "gzip, br", multi)),
        ("/identity".into(), Canned::new("200", "OK", "identity", p.clone())),
        // Chunked framing: no Content-Length, so the wire size is only known
        // to the framing decoder.
        (
            "/gzip-chunked".into(),
            Canned {
                chunked: true,
                ..Canned::new("200", "OK", "gzip", gzip_bytes(&p))
            },
        ),
        // A 304 carries no body (RFC 9110 §6.4.1) even when it names a coding.
        (
            "/notmodified".into(),
            Canned {
                status: "304",
                reason: "Not Modified",
                headers: vec![
                    ("Content-Encoding".into(), "gzip".into()),
                    ("Content-Length".into(), gzip_bytes(&p).len().to_string()),
                ],
                body: Vec::new(),
                chunked: false,
            },
        ),
        // Corrupt: the header promises gzip, the body is not gzip.
        ("/corrupt".into(), Canned::new("200", "OK", "gzip", b"not gzip at all".to_vec())),
        // Unsupported coding: Chrome fails the load
        // (net::ERR_CONTENT_DECODING_FAILED), it does not pass bytes through.
        ("/unknown".into(), Canned::new("200", "OK", "exi", b"\x00\x01\x02".to_vec())),
        // No coding at all: the control case.
        (
            "/plain".into(),
            Canned {
                headers: vec![
                    ("Content-Type".into(), "text/plain; charset=utf-8".into()),
                    ("Content-Length".into(), p.len().to_string()),
                ],
                ..Canned::new("200", "OK", "gzip", p.clone())
            },
        ),
    ]
}

fn client() -> Client {
    Client::new(ClientConfig::default()).expect("client builds")
}

fn get(url: &str) -> Request {
    Request::get(Url::parse(url).expect("url"))
}

/// Fetch `path` and return the response.
fn fetch(addr: std::net::SocketAddr, path: &str) -> net::h1::Response {
    let mut c = client();
    let url = format!("http://127.0.0.1:{}{path}", addr.port());
    let (resp, _chain) = c.fetch(get(&url)).unwrap_or_else(|e| panic!("fetch {path}: {e}"));
    resp
}

// ---------------------------------------------------------------------------
// Decoding, per coding
// ---------------------------------------------------------------------------

#[test]
fn gzip_response_body_is_decoded() {
    let (addr, _seen) = start_server(fixture_routes());
    let resp = fetch(addr, "/gzip");
    assert_eq!(resp.body, payload(), "gzip body must arrive decoded");
    assert_eq!(resp.status, 200);
    // Chrome keeps the origin's headers on the reported response.
    assert_eq!(resp.header("Content-Encoding"), Some("gzip"));
    assert_eq!(resp.header("Content-Type"), Some("text/plain; charset=utf-8"));
}

#[test]
fn brotli_deflate_and_zstd_bodies_are_decoded() {
    let (addr, _seen) = start_server(fixture_routes());
    for path in ["/br", "/deflate", "/raw-deflate", "/zstd"] {
        let resp = fetch(addr, path);
        assert_eq!(resp.body, payload(), "{path} must arrive decoded");
    }
}

#[test]
fn multi_coding_list_is_decoded_in_reverse_order() {
    // `Content-Encoding: gzip, br` = gzip first, then br.
    let (addr, _seen) = start_server(fixture_routes());
    let resp = fetch(addr, "/multi");
    assert_eq!(resp.body, payload(), "layered codings must all come off");
    assert_eq!(resp.header("Content-Encoding"), Some("gzip, br"));
}

#[test]
fn chunked_gzip_body_is_decoded_without_content_length() {
    let (addr, _seen) = start_server(fixture_routes());
    let resp = fetch(addr, "/gzip-chunked");
    assert_eq!(resp.body, payload(), "chunked gzip must arrive decoded");
}

#[test]
fn identity_and_plain_bodies_pass_through_untouched() {
    let (addr, _seen) = start_server(fixture_routes());
    let identity = fetch(addr, "/identity");
    assert_eq!(identity.body, payload());
    assert_eq!(identity.header("Content-Encoding"), Some("identity"));
    let plain = fetch(addr, "/plain");
    assert_eq!(plain.body, payload());
    assert_eq!(plain.header("Content-Encoding"), None);
}

#[test]
fn not_modified_is_not_decoded() {
    let (addr, _seen) = start_server(fixture_routes());
    let resp = fetch(addr, "/notmodified");
    assert_eq!(resp.status, 304);
    assert!(resp.body.is_empty(), "a 304 carries no body");
    // The header survives untouched — nothing was decoded.
    assert_eq!(resp.header("Content-Encoding"), Some("gzip"));
}

// ---------------------------------------------------------------------------
// Failure modes: typed errors, never silent garbage
// ---------------------------------------------------------------------------

#[test]
fn corrupt_gzip_is_a_typed_error() {
    let (addr, _seen) = start_server(fixture_routes());
    let mut c = client();
    let url = format!("http://127.0.0.1:{}/corrupt", addr.port());
    let err = c.fetch(get(&url)).expect_err("corrupt gzip must fail");
    assert!(
        matches!(err, NetError::ContentDecoding(ref m) if m.starts_with("gzip")),
        "expected a gzip content-decoding error, got {err:?}"
    );
}

#[test]
fn unsupported_coding_is_a_typed_error() {
    let (addr, _seen) = start_server(fixture_routes());
    let mut c = client();
    let url = format!("http://127.0.0.1:{}/unknown", addr.port());
    let err = c.fetch(get(&url)).expect_err("unknown coding must fail");
    assert!(
        matches!(err, NetError::ContentDecoding(ref m) if m.contains("exi")),
        "expected an unsupported-coding error, got {err:?}"
    );
}

// ---------------------------------------------------------------------------
// Accept-Encoding negotiation
// ---------------------------------------------------------------------------

#[test]
fn accept_encoding_is_chromes_value_on_every_request() {
    let (addr, seen) = start_server(fixture_routes());
    let mut c = client();
    let url = format!("http://127.0.0.1:{}/plain", addr.port());

    // GET.
    c.fetch(get(&url)).expect("get");
    // POST with a body.
    let mut post = get(&url);
    post.method = "POST".into();
    post.body = b"a=1".to_vec();
    c.fetch(post).expect("post");

    let seen = seen.lock().unwrap();
    assert_eq!(seen.accept_encoding.len(), 2, "both requests reached the server");
    for value in &seen.accept_encoding {
        assert_eq!(
            value.as_deref(),
            Some("gzip, deflate, br, zstd"),
            "Chrome 131's Accept-Encoding value, on every ordinary request"
        );
    }
}

#[test]
fn accept_encoding_is_last_on_the_wire() {
    // Chrome writes Accept-Encoding LAST on h1 (wire-order.json). The client
    // appends it to the caller's header list, so it must land after every
    // caller header — and the `sec-fetch-*` splice must not push it up.
    let (addr, seen) = start_server(fixture_routes());
    let mut c = client();
    let url = format!("http://127.0.0.1:{}/plain", addr.port());
    let mut req = get(&url);
    req.headers.append("Accept", "*/*");
    req.headers.append("User-Agent", "W175A");
    c.fetch(req).expect("get");
    let seen = seen.lock().unwrap();
    let head = seen.heads.last().expect("one request");
    let names: Vec<String> = head
        .lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .map(|(n, _)| n.trim().to_ascii_lowercase())
        .collect();
    let at = names
        .iter()
        .position(|n| n == "accept-encoding")
        .expect("accept-encoding on the wire");
    assert_eq!(
        at,
        names.len() - 1,
        "accept-encoding must be the LAST header, got {names:?}"
    );
    assert!(at > names.iter().position(|n| n == "accept").unwrap());
    assert!(at > names.iter().position(|n| n == "user-agent").unwrap());
}

#[test]
fn caller_set_accept_encoding_is_preserved() {
    let (addr, seen) = start_server(fixture_routes());
    let mut c = client();
    let url = format!("http://127.0.0.1:{}/plain", addr.port());
    let mut req = get(&url);
    req.headers.append("Accept-Encoding", "identity");
    c.fetch(req).expect("get");
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen.accept_encoding.last().unwrap().as_deref(),
        Some("identity"),
        "an explicit caller negotiation wins"
    );
}

#[test]
fn upgrade_requests_carry_no_accept_encoding() {
    // The WebSocket handshake (and any protocol upgrade) is the one request
    // Chrome does NOT send Accept-Encoding on.
    let (addr, seen) = start_server(fixture_routes());
    let mut c = client();
    let url = format!("http://127.0.0.1:{}/plain", addr.port());
    let mut req = get(&url);
    req.headers.append("Connection", "Upgrade");
    req.headers.append("Upgrade", "websocket");
    c.fetch(req).expect("get");
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen.accept_encoding.last().unwrap().as_deref(),
        None,
        "an upgrade request must not negotiate a content coding"
    );
}

// ---------------------------------------------------------------------------
// The CDP reporter: encodedDataLength counts the COMPRESSED bytes
// ---------------------------------------------------------------------------

#[test]
fn encoded_data_length_counts_the_encoded_body() {
    let (addr, _seen) = start_server(fixture_routes());
    let resp = fetch(addr, "/gzip");
    let decoded_len = resp.body.len();
    let head_only = chrome_encoded_data_length(&resp, true);
    let full = chrome_encoded_data_length(&resp, false);
    // The body term must be the ENCODED length, which the origin declared in
    // Content-Length — strictly smaller than the decoded body here.
    let encoded_len: usize = resp
        .header("Content-Length")
        .unwrap()
        .parse()
        .expect("content-length");
    assert!(
        encoded_len < decoded_len,
        "the fixture must actually compress ({encoded_len} vs {decoded_len})"
    );
    assert_eq!(
        full - head_only,
        encoded_len as i64,
        "encodedDataLength counts the wire bytes, not the decoded ones"
    );
    assert_eq!(decoded_len, payload().len(), "the body itself is decoded");
}

#[test]
fn encoded_data_length_of_a_plain_body_is_its_length() {
    let (addr, _seen) = start_server(fixture_routes());
    let resp = fetch(addr, "/plain");
    let head_only = chrome_encoded_data_length(&resp, true);
    assert_eq!(
        chrome_encoded_data_length(&resp, false) - head_only,
        payload().len() as i64,
        "an unencoded body's wire size is its own length"
    );
}