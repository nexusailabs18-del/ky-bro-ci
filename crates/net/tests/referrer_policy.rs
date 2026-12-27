//! KYVELIX-W205A: Referrer Policy — the `Referer` header on the wire.
//!
//! Two layers of proof, mirroring `fetch_metadata.rs`:
//!
//! 1. **Loopback fixture server** — the real `net::Client` fetch path against a
//!    TCP listener that records the request head it was sent, so the values
//!    asserted are the bytes that actually crossed the socket. This layer
//!    catches a wrong wire position, a duplicated header, or a transport that
//!    forgot to inject.
//! 2. **`Request::to_bytes()` / `redirect_request`** — the full policy matrix
//!    (every policy × same-origin/cross-origin/downgrade) and the §8.2
//!    redirect-policy replacement, without a network round trip.
//!
//! Chrome's golden wire order (`fixtures/request-will-be-sent/wire-order.json`)
//! puts `Referer` after the `sec-fetch-*` group and before `Accept-Encoding`:
//!
//! ```text
//! ... Accept, sec-fetch-site, sec-fetch-mode, sec-fetch-user, sec-fetch-dest,
//! Referer, Accept-Encoding
//! ```
//!
//! The fixture server listens on loopback, which IS a potentially trustworthy
//! URL, so the loopback layer exercises the trustworthy path (a loopback target
//! can never be a downgrade — those cases are unit-tested in
//! `src/referrer.rs` against non-loopback hosts).

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use net::client::redirect_request;
use net::referrer::ReferrerPolicy;
use net::{Client, ClientConfig, Headers, Request, Response};
use url::Url;

/// How long the fixture server blocks on a read before giving up, so a server
/// thread can never outlive its test.
const IO_TIMEOUT: Duration = Duration::from_secs(3);

// ---------------------------------------------------------------------------
// Fixture servers
// ---------------------------------------------------------------------------

/// Serve up to `max_accepts` connections, recording the head of the first
/// request on each into `heads` (in arrival order).
///
/// Every response is `Connection: close`, so one request == one connection ==
/// one recorded head.
fn recording_server(
    listener: TcpListener,
    heads: Arc<Mutex<Vec<String>>>,
    max_accepts: usize,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        for _ in 0..max_accepts {
            let Ok((mut stream, _)) = listener.accept() else { break };
            stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
            let mut buf: Vec<u8> = Vec::new();
            let Some(head) = read_request(&mut stream, &mut buf) else {
                let _ = stream.shutdown(Shutdown::Both);
                continue;
            };
            heads.lock().expect("heads lock").push(head);
            let body = b"ok";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            if stream.write_all(resp.as_bytes()).is_err() || stream.write_all(body).is_err() {
                continue;
            }
            let _ = stream.shutdown(Shutdown::Both);
        }
    })
}

/// A two-hop redirect server: the FIRST request is answered with `302` +
/// `Location: /second` + the given `Referrer-Policy` header lines; every later
/// request with `200`.
///
/// The heads of both hops are recorded, so the test can assert what the second
/// hop actually carried after the policy replacement.
fn redirect_server(
    listener: TcpListener,
    heads: Arc<Mutex<Vec<String>>>,
    policy_headers: Vec<String>,
) -> thread::JoinHandle<()> {
    // Three accepts: the two hops plus the test's wakeup connection.
    const MAX_ACCEPTS: usize = 3;
    thread::spawn(move || {
        let mut served = 0usize;
        for _ in 0..MAX_ACCEPTS {
            let Ok((mut stream, _)) = listener.accept() else { break };
            stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
            let mut buf: Vec<u8> = Vec::new();
            let Some(head) = read_request(&mut stream, &mut buf) else {
                let _ = stream.shutdown(Shutdown::Both);
                continue;
            };
            heads.lock().expect("heads lock").push(head);
            served += 1;
            let resp = if served == 1 {
                let mut lines = String::from("HTTP/1.1 302 Found\r\nLocation: /second\r\n");
                for p in &policy_headers {
                    lines.push_str(&format!("Referrer-Policy: {p}\r\n"));
                }
                lines.push_str("Content-Length: 0\r\nConnection: close\r\n\r\n");
                lines
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                    .to_string()
            };
            if stream.write_all(resp.as_bytes()).is_err() {
                continue;
            }
            let _ = stream.shutdown(Shutdown::Both);
        }
    })
}

/// Read one complete request head off `stream` (`buf` carries over-read bytes).
fn read_request(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Option<String> {
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = find(buf, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_string();
            let cl = content_length(&head).unwrap_or(0);
            let total = end + 4 + cl;
            while buf.len() < total {
                match stream.read(&mut chunk) {
                    Ok(0) => return None,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(_) => return None,
                }
            }
            let full = String::from_utf8_lossy(&buf[..total]).to_string();
            buf.drain(..total);
            return Some(full);
        }
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => return None,
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn content_length(head: &str) -> Option<usize> {
    head.lines().find_map(|l| {
        let (n, v) = l.split_once(':')?;
        n.eq_ignore_ascii_case("content-length")
            .then(|| v.trim().parse::<usize>().ok())
            .flatten()
    })
}

/// Wake the bounded accept loop so its thread can exit and be joined.
fn wakeup(listener: &TcpListener) {
    if let Ok(addr) = listener.local_addr() {
        if let Ok(s) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) {
            let _ = s.shutdown(Shutdown::Write);
        }
    }
}

// ---------------------------------------------------------------------------
// Head parsing
// ---------------------------------------------------------------------------

/// The request head's field lines, in wire order, as `(name, value)`.
fn head_pairs(head: &str) -> Vec<(String, String)> {
    head.lines()
        .skip(1)
        .filter_map(|l| {
            let (n, v) = l.split_once(':')?;
            Some((n.trim().to_string(), v.trim().to_string()))
        })
        .collect()
}

/// The value of field `name` (case-insensitive), or `None` when absent.
fn field<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// How many times field `name` appears — Chrome sends it at most once.
fn count(pairs: &[(String, String)], name: &str) -> usize {
    pairs.iter().filter(|(n, _)| n.eq_ignore_ascii_case(name)).count()
}

/// The recorded heads, in arrival order.
fn heads_of(heads: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    heads.lock().expect("heads lock").clone()
}

/// The one head the fixture recorded (every single-request test sends one).
fn only_head(heads: &Arc<Mutex<Vec<String>>>) -> String {
    let guard = heads.lock().expect("heads lock");
    assert_eq!(guard.len(), 1, "exactly one request must have been recorded");
    guard[0].clone()
}

// ---------------------------------------------------------------------------
// Request builders
// ---------------------------------------------------------------------------

/// A request to `url` with Chrome's h1 `Accept` present, so the wire-position
/// assertions have something to anchor on (the client appends
/// `Accept-Encoding` itself, at the choke point).
fn ref_request(url: Url, referrer: &str, policy: ReferrerPolicy) -> Request {
    let mut req = Request::get(url)
        .with_referrer(Url::parse(referrer).expect("referrer url parses"))
        .with_referrer_policy(policy);
    req.headers.append("Accept", "*/*");
    req
}

/// A redirect response to `location`, optionally carrying `Referrer-Policy`.
fn redirect_to(status: u16, location: &str, policy: Option<&str>) -> Response {
    let mut h = Headers::new();
    h.append("Location", location);
    if let Some(p) = policy {
        h.append("Referrer-Policy", p);
    }
    Response {
        status,
        reason: "Found".into(),
        http_minor: 1,
        headers: h,
        body: Vec::new(),
        keep_alive: false,
    }
}

/// The `Referer` value a serialized request carries.
fn referer_of(req: &Request) -> Option<String> {
    let bytes = req.to_bytes().expect("serialize");
    let text = String::from_utf8(bytes).expect("utf8");
    field(&head_pairs(&text), "Referer").map(str::to_string)
}

// ---------------------------------------------------------------------------
// Loopback: the real client path
// ---------------------------------------------------------------------------

#[test]
fn h1_default_policy_same_origin_sends_the_full_url() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/page")).unwrap();
    // A subresource on the page itself: same-origin referrer, default policy.
    let req = ref_request(
        url,
        &format!("http://127.0.0.1:{port}/doc?q#frag"),
        ReferrerPolicy::default(),
    );
    let resp = client.fetch_once(&req).expect("request succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    // Same-origin under the default policy: the full URL, fragment stripped.
    assert_eq!(field(&pairs, "Referer"), Some(format!("http://127.0.0.1:{port}/doc?q").as_str()));
    assert_eq!(count(&pairs, "Referer"), 1, "Referer must be sent exactly once");

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_default_policy_cross_origin_sends_the_origin_only() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/page")).unwrap();
    // A navigation from another site: cross-origin referrer, default policy.
    let req = ref_request(url, "https://example.com/doc?q#frag", ReferrerPolicy::default());
    let resp = client.fetch_once(&req).expect("request succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    // Cross-origin under the default policy: the origin, with the trailing
    // slash the spec appends.
    assert_eq!(field(&pairs, "Referer"), Some("https://example.com/"));

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_no_referrer_policy_sends_no_header() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/page")).unwrap();
    let req = ref_request(url, &format!("http://127.0.0.1:{port}/doc"), ReferrerPolicy::NoReferrer);
    let resp = client.fetch_once(&req).expect("request succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    assert_eq!(field(&pairs, "Referer"), None, "no-referrer sends nothing at all");

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_unsafe_url_policy_sends_the_full_url_cross_origin() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/page")).unwrap();
    let req = ref_request(url, "https://example.com/sekrit?a#f", ReferrerPolicy::UnsafeUrl);
    let resp = client.fetch_once(&req).expect("request succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    assert_eq!(field(&pairs, "Referer"), Some("https://example.com/sekrit?a"));

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_origin_policy_sends_the_origin_even_same_origin() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/page")).unwrap();
    let req = ref_request(
        url,
        &format!("http://127.0.0.1:{port}/doc?q"),
        ReferrerPolicy::Origin,
    );
    let resp = client.fetch_once(&req).expect("request succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    assert_eq!(field(&pairs, "Referer"), Some(format!("http://127.0.0.1:{port}/").as_str()));

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_referer_lands_after_the_sec_fetch_group() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/page")).unwrap();
    // A cross-site navigation: the request carries the full `sec-fetch-*` group
    // (Chrome's wire order) AND the Referer, so the position of the latter
    // relative to the group is observable on the socket. `skip_lna` keeps the
    // Local Network Access preflight out of the way: its initiator is public
    // and its target is loopback, so without it the fixture would record an
    // OPTIONS hop first (exactly as Chrome would preflight — but that is
    // W188A's test, not this one).
    let req = ref_request(url, "https://example.com/doc", ReferrerPolicy::default())
        .with_skip_lna()
        .with_fetch_metadata(
            net::fetch_metadata::FetchMetadata::new(
                Url::parse(&format!("http://127.0.0.1:{port}/page")).unwrap(),
                net::fetch_metadata::FetchDest::Document,
                net::fetch_metadata::FetchMode::Navigate,
            )
            .with_initiator(Some(
                net::fetch_metadata::Origin::from_url(&Url::parse("https://example.com").unwrap())
                    .expect("origin"),
            )),
        );
    let resp = client.fetch_once(&req).expect("request succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    let order: Vec<&str> = pairs.iter().map(|(n, _)| n.as_str()).collect();
    let referer_at = order
        .iter()
        .position(|n| n.eq_ignore_ascii_case("Referer"))
        .expect("Referer present");
    let dest_at = order
        .iter()
        .position(|n| n.eq_ignore_ascii_case("sec-fetch-dest"))
        .expect("sec-fetch-dest present");
    let ae_at = order
        .iter()
        .position(|n| n.eq_ignore_ascii_case("Accept-Encoding"))
        .expect("Accept-Encoding present");
    assert!(dest_at < referer_at, "Referer comes after the sec-fetch group: {order:?}");
    assert!(referer_at < ae_at, "Referer comes before Accept-Encoding: {order:?}");
    assert_eq!(field(&pairs, "Referer"), Some("https://example.com/"));

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_a_caller_set_referer_is_never_duplicated() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/page")).unwrap();
    // An embedding that already decided the value (the CDP wire builder does):
    // the field-driven injection must not duplicate or override it.
    let mut req = ref_request(url, "https://example.com/doc", ReferrerPolicy::default());
    req.headers.append("Referer", "https://caller.example/");
    let resp = client.fetch_once(&req).expect("request succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    assert_eq!(field(&pairs, "Referer"), Some("https://caller.example/"));
    assert_eq!(count(&pairs, "Referer"), 1, "the explicit value wins, exactly once");

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_redirect_replaces_the_policy_and_keeps_the_original_referrer() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    // The first hop answers with `Referrer-Policy: no-referrer`, so the second
    // hop must carry no `Referer` at all — even though the request still has
    // its original referrer URL.
    let server = redirect_server(
        listener.try_clone().expect("clone listener"),
        Arc::clone(&heads),
        vec!["no-referrer".to_string()],
    );

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/first")).unwrap();
    let req = ref_request(url, "https://example.com/doc?q", ReferrerPolicy::default());
    let (resp, hops) = client.fetch(req).expect("redirect chain succeeds");
    assert_eq!(resp.status, 200);
    assert_eq!(hops.len(), 1, "one redirect hop was followed");

    let all = heads_of(&heads);
    assert_eq!(all.len(), 2, "both hops reached the fixture server");
    let first = head_pairs(&all[0]);
    let second = head_pairs(&all[1]);
    // Hop 1: default policy, cross-origin referrer → the origin.
    assert_eq!(field(&first, "Referer"), Some("https://example.com/"));
    // Hop 2: the response's `Referrer-Policy: no-referrer` replaced the
    // request's policy (§8.2) → nothing at all.
    assert_eq!(field(&second, "Referer"), None);

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_redirect_policy_does_not_move_the_referrer_url() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    // `unsafe-url` on the redirect response: the second hop sends the FULL
    // referrer URL — and it is still the ORIGINAL initiator's URL, not the
    // redirecting page's.
    let server = redirect_server(
        listener.try_clone().expect("clone listener"),
        Arc::clone(&heads),
        vec!["unsafe-url".to_string()],
    );

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/first")).unwrap();
    let req = ref_request(url, "https://example.com/doc?q", ReferrerPolicy::default());
    let (resp, _hops) = client.fetch(req).expect("redirect chain succeeds");
    assert_eq!(resp.status, 200);

    let all = heads_of(&heads);
    assert_eq!(all.len(), 2, "both hops reached the fixture server");
    let second = head_pairs(&all[1]);
    assert_eq!(
        field(&second, "Referer"),
        Some("https://example.com/doc?q"),
        "the referrer stays the initiator's URL across the hop"
    );

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

// ---------------------------------------------------------------------------
// Serializer: the full policy matrix without a socket
// ---------------------------------------------------------------------------

/// The §8.3 matrix, asserted on the serializer's own output.
fn matrix(policy: ReferrerPolicy, referrer: &str, target: &str, expect: Option<&str>) {
    let req = ref_request(Url::parse(target).unwrap(), referrer, policy);
    assert_eq!(referer_of(&req).as_deref(), expect, "{policy} from {referrer} to {target}");
}

#[test]
fn serializer_default_policy_matrix() {
    let p = ReferrerPolicy::default();
    matrix(p, "https://example.com/a?q#f", "https://example.com/b", Some("https://example.com/a?q"));
    matrix(p, "https://example.com/a", "https://other.example/b", Some("https://example.com/"));
    matrix(p, "https://example.com/a", "http://other.example/b", None);
    matrix(p, "https://example.com/a", "http://example.com:8080/b", None);
    matrix(p, "http://127.0.0.1:8000/a", "http://127.0.0.1:9000/b", Some("http://127.0.0.1:8000/"));
    matrix(p, "http://example.com/a", "http://other.example/b", Some("http://example.com/"));
    matrix(p, "http://example.com/a", "https://example.com/b", Some("http://example.com/"));
}

#[test]
fn serializer_every_policy_matrix() {
    matrix(ReferrerPolicy::NoReferrer, "https://example.com/a", "https://example.com/b", None);
    matrix(ReferrerPolicy::NoReferrerWhenDowngrade, "https://example.com/a", "https://example.com/b", Some("https://example.com/a"));
    matrix(ReferrerPolicy::NoReferrerWhenDowngrade, "https://example.com/a", "http://other.example/b", None);
    matrix(ReferrerPolicy::SameOrigin, "https://example.com/a", "https://example.com/b", Some("https://example.com/a"));
    matrix(ReferrerPolicy::SameOrigin, "https://example.com/a", "https://other.example/b", None);
    matrix(ReferrerPolicy::Origin, "https://example.com/a?q", "https://example.com/b", Some("https://example.com/"));
    matrix(ReferrerPolicy::Origin, "https://example.com/a", "http://other.example/b", Some("https://example.com/"));
    matrix(ReferrerPolicy::StrictOrigin, "https://example.com/a", "https://example.com/b", Some("https://example.com/"));
    matrix(ReferrerPolicy::StrictOrigin, "https://example.com/a", "http://other.example/b", None);
    matrix(ReferrerPolicy::OriginWhenCrossOrigin, "https://example.com/a", "https://example.com/b", Some("https://example.com/a"));
    matrix(ReferrerPolicy::OriginWhenCrossOrigin, "https://example.com/a", "https://other.example/b", Some("https://example.com/"));
    matrix(ReferrerPolicy::OriginWhenCrossOrigin, "https://example.com/a", "http://other.example/b", Some("https://example.com/"));
    matrix(ReferrerPolicy::UnsafeUrl, "https://example.com/sekrit?a#f", "https://example.com/b", Some("https://example.com/sekrit?a"));
    matrix(ReferrerPolicy::UnsafeUrl, "https://example.com/sekrit", "http://other.example/b", Some("https://example.com/sekrit"));
}

#[test]
fn serializer_no_referrer_field_means_no_header() {
    let mut req = Request::get(Url::parse("https://example.com/b").unwrap());
    req.headers.append("Accept", "*/*");
    assert_eq!(referer_of(&req), None);
    let bytes = req.to_bytes().expect("serialize");
    let text = String::from_utf8(bytes).expect("utf8");
    assert!(!text.contains("Referer"), "no field, no header: {text}");
}

#[test]
fn serializer_lands_after_the_sec_fetch_group() {
    let url = Url::parse("https://example.com/b").unwrap();
    let mut req = ref_request(url.clone(), "https://other.example/a", ReferrerPolicy::default());
    req.headers.append("Sec-Fetch-Dest", "script");
    req.headers.append("Accept-Encoding", "gzip");
    let bytes = req.to_bytes().expect("serialize");
    let text = String::from_utf8(bytes).expect("utf8");
    let pairs = head_pairs(&text);
    let order: Vec<&str> = pairs.iter().map(|(n, _)| n.as_str()).collect();
    // KYVELIX-WKA29: `Connection: keep-alive` is Chrome's SECOND wire header on
    // every request kind — navigation, redirect follow-up, subresource and form
    // POST (crates/net/tests/fixtures/request-will-be-sent/wire-order.json, and
    // the live capture in crates/net/tests/identity/reference/
    // chrome131-identity.json, `h1.header_order`).
    assert_eq!(
        order,
        vec!["Host", "Connection", "Accept", "Sec-Fetch-Dest", "Referer", "Accept-Encoding"],
        "Chrome's wire order: Host, Connection, Accept, sec-fetch group, Referer, Accept-Encoding"
    );
}

#[test]
fn serializer_a_caller_set_referer_is_never_duplicated() {
    let url = Url::parse("https://example.com/b").unwrap();
    let mut req = ref_request(url, "https://other.example/a", ReferrerPolicy::default());
    req.headers.append("Referer", "https://caller.example/");
    assert_eq!(referer_of(&req).as_deref(), Some("https://caller.example/"));
    let bytes = req.to_bytes().expect("serialize");
    let text = String::from_utf8(bytes).expect("utf8");
    assert_eq!(text.matches("Referer").count(), 1, "exactly one Referer line");
}

#[test]
fn serializer_local_scheme_referrers_send_nothing() {
    for r in ["data:text/html,x", "about:blank", "blob:https://example.com/1"] {
        matrix(ReferrerPolicy::UnsafeUrl, r, "https://example.com/b", None);
    }
}

// ---------------------------------------------------------------------------
// Redirect: §8.2 set request's referrer policy on redirect
// ---------------------------------------------------------------------------

#[test]
fn redirect_replaces_the_policy_when_the_response_declares_one() {
    let url = Url::parse("https://example.com/a").unwrap();
    let req = ref_request(url, "https://example.com/doc?q", ReferrerPolicy::default());

    // §8.2: a non-empty parse result REPLACES the request's policy.
    let hop = redirect_request(&req, &redirect_to(302, "https://example.com/b", Some("no-referrer")))
        .expect("hop");
    assert_eq!(hop.referrer_policy, ReferrerPolicy::NoReferrer);
    assert_eq!(referer_of(&hop), None);
    // The referrer URL itself is untouched.
    assert_eq!(hop.referrer.as_ref().map(|u| u.as_str()), Some("https://example.com/doc?q"));

    // An unknown value is ignored, so the previous policy survives.
    let hop = redirect_request(&req, &redirect_to(302, "https://example.com/b", Some("bogus")))
        .expect("hop");
    assert_eq!(hop.referrer_policy, ReferrerPolicy::default());

    // No header at all: same.
    let hop = redirect_request(&req, &redirect_to(302, "https://example.com/b", None)).expect("hop");
    assert_eq!(hop.referrer_policy, ReferrerPolicy::default());

    // A comma list: the LAST valid token wins, as §8.1 says.
    let hop = redirect_request(
        &req,
        &redirect_to(302, "https://example.com/b", Some("origin, unsafe-url")),
    )
    .expect("hop");
    assert_eq!(hop.referrer_policy, ReferrerPolicy::UnsafeUrl);
}

#[test]
fn redirect_keeps_the_referrer_url_fixed_across_the_chain() {
    // a.com → b.com → c.com: every hop reports a.com, because Fetch keeps
    // `request`'s referrer fixed at the initiator URL.
    let first = Url::parse("https://a.example/start").unwrap();
    let req = ref_request(first.clone(), "https://initiator.example/doc?q", ReferrerPolicy::default());

    let hop1 = redirect_request(&req, &redirect_to(302, "https://b.example/mid", None)).expect("hop 1");
    assert_eq!(referer_of(&hop1).as_deref(), Some("https://initiator.example/"));

    let hop2 = redirect_request(&hop1, &redirect_to(302, "https://c.example/end", None)).expect("hop 2");
    assert_eq!(referer_of(&hop2).as_deref(), Some("https://initiator.example/"));

    // With `unsafe-url` the full initiator URL survives every hop.
    let req = ref_request(first.clone(), "https://initiator.example/doc?q", ReferrerPolicy::UnsafeUrl);
    let hop1 = redirect_request(&req, &redirect_to(302, "https://b.example/mid", None)).expect("hop 1");
    let hop2 = redirect_request(&hop1, &redirect_to(302, "https://c.example/end", None)).expect("hop 2");
    assert_eq!(referer_of(&hop2).as_deref(), Some("https://initiator.example/doc?q"));
}

#[test]
fn redirect_policy_applies_to_the_next_hop_only_from_there_on() {
    // The policy a response declares is in force from the NEXT hop onward; a
    // later response can replace it again.
    let first = Url::parse("https://a.example/start").unwrap();
    let req = ref_request(first, "https://initiator.example/doc?q", ReferrerPolicy::default());

    let hop1 = redirect_request(&req, &redirect_to(302, "https://b.example/mid", Some("no-referrer")))
        .expect("hop 1");
    assert_eq!(referer_of(&hop1), None);

    let hop2 = redirect_request(&hop1, &redirect_to(302, "https://c.example/end", Some("unsafe-url")))
        .expect("hop 2");
    assert_eq!(hop2.referrer_policy, ReferrerPolicy::UnsafeUrl);
    assert_eq!(referer_of(&hop2).as_deref(), Some("https://initiator.example/doc?q"));
}