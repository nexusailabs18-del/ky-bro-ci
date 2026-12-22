//! KYVELIX-W150A: Fetch Metadata (`Sec-Fetch-*`) on the wire.
//!
//! Two layers of proof, both against the real serializer:
//!
//! 1. **Loopback fixture server** — the real `net::Client` fetch path against a
//!    TCP listener that records the request head it was sent, so the values
//!    asserted are the bytes that actually crossed the socket. This is the
//!    layer that catches a wrong wire position, a duplicated header, or a
//!    transport that forgot to inject.
//! 2. **`Request::to_bytes()`** — the full value matrix (site/mode/user/dest/
//!    storage-access, redirect chains, the trustworthy-URL gate) without a
//!    network round trip, plus the same assertions the WPT
//!    `fetch/metadata/generated` corpus makes.
//!
//! Chrome's golden wire order (captured in
//! `fixtures/request-will-be-sent/wire-order.json`) puts the group right after
//! `Accept` and before `Accept-Encoding`/`Referer`:
//!
//! ```text
//! Host, Connection, [sec-ch-ua*, Accept-Language, Upgrade-Insecure-Requests,
//! User-Agent,] Accept, sec-fetch-site, sec-fetch-mode, sec-fetch-user,
//! sec-fetch-dest, [Referer,] Accept-Encoding
//! ```
//!
//! Note the fixture server listens on loopback, which IS a potentially
//! trustworthy URL (Secure Contexts §3.1), so `Sec-Fetch-*` are expected here
//! on plain `http` — exactly as Chrome behaves against `http://127.0.0.1`.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use net::fetch_metadata::{FetchDest, FetchMetadata, FetchMode, Origin, StorageAccess};
use net::url::{host_header, request_target};
use net::{Client, ClientConfig, Headers, Request, Response};
use net::client::redirect_request;
use url::Url;

/// How long the fixture server blocks on a read before giving up, so a server
/// thread can never outlive its test.
const IO_TIMEOUT: Duration = Duration::from_secs(3);

// ---------------------------------------------------------------------------
// Fixture server
// ---------------------------------------------------------------------------

/// Serve up to `max_accepts` connections, recording the head of the first
/// request on each into `heads` (in arrival order).
///
/// Every response is `Connection: close`, so one request == one connection ==
/// one recorded head: the assertion side never has to guess which head belongs
/// to which request.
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
///
/// The request line and pseudo-headers are skipped; a field with no value is
/// kept as `(name, "")` so its POSITION is still observable.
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

/// How many times field `name` appears — Chrome sends each of these once.
fn count(pairs: &[(String, String)], name: &str) -> usize {
    pairs.iter().filter(|(n, _)| n.eq_ignore_ascii_case(name)).count()
}

/// Every `Sec-Fetch-*` field present, in wire order.
fn sec_fetch_fields(pairs: &[(String, String)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .filter(|(n, _)| n.to_ascii_lowercase().starts_with("sec-fetch-"))
        .cloned()
        .collect()
}

/// The one head the fixture recorded (every test sends exactly one request).
fn only_head(heads: &Arc<Mutex<Vec<String>>>) -> String {
    let guard = heads.lock().expect("heads lock");
    assert_eq!(guard.len(), 1, "exactly one request must have been recorded");
    guard[0].clone()
}

// ---------------------------------------------------------------------------
// Request builders
// ---------------------------------------------------------------------------

/// A request to `url` carrying Fetch Metadata, with Chrome's h1 `Accept`
/// present so the wire-position assertions have something to anchor on.
fn meta_request(url: Url, meta: FetchMetadata) -> Request {
    let mut req = Request::get(url).with_fetch_metadata(meta);
    req.headers.append("Accept", "*/*");
    req
}

fn origin_of(s: &str) -> Origin {
    Origin::from_url(&Url::parse(s).expect("origin url parses")).expect("origin")
}

fn meta(
    url: Url,
    initiator: Option<&str>,
    dest: FetchDest,
    mode: FetchMode,
) -> FetchMetadata {
    FetchMetadata::new(url, dest, mode).with_initiator(initiator.map(origin_of))
}

// ---------------------------------------------------------------------------
// Loopback: the real client path
// ---------------------------------------------------------------------------

#[test]
fn h1_navigation_same_origin_with_user_activation() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/page")).unwrap();
    // A link click on the page itself: same-origin initiator + user activation.
    let req = meta_request(
        url.clone(),
        FetchMetadata::new(url, FetchDest::Document, FetchMode::Navigate)
            .with_initiator(Some(origin_of(&format!("http://127.0.0.1:{port}"))))
            .with_user_activation(true),
    );
    let resp = client.fetch_once(&req).expect("navigation succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    assert_eq!(field(&pairs, "Sec-Fetch-Site"), Some("same-origin"));
    assert_eq!(field(&pairs, "Sec-Fetch-Mode"), Some("navigate"));
    assert_eq!(field(&pairs, "Sec-Fetch-User"), Some("?1"));
    assert_eq!(field(&pairs, "Sec-Fetch-Dest"), Some("document"));
    for (n, _) in sec_fetch_fields(&pairs) {
        assert_eq!(count(&pairs, &n), 1, "{n} must be sent exactly once");
    }

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_navigation_cross_site_has_no_user_header() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/page")).unwrap();
    // A navigation from another site: cross-site, and no activation.
    let req = meta_request(
        url,
        FetchMetadata::new(
            Url::parse(&format!("http://127.0.0.1:{port}/page")).unwrap(),
            FetchDest::Document,
            FetchMode::Navigate,
        )
        .with_initiator(Some(origin_of("https://example.com"))),
    )
    // KYVELIX-W188A: a public initiator reaching a loopback target is exactly
    // the shape Local Network Access preflights, and that is covered by
    // `tests/lna_preflight.rs`. This test is about the `Sec-Fetch-*` group, so
    // it opts out of the preflight rather than modelling a request the engine
    // would now block.
    .with_skip_lna();
    let resp = client.fetch_once(&req).expect("navigation succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    assert_eq!(field(&pairs, "Sec-Fetch-Site"), Some("cross-site"));
    assert_eq!(field(&pairs, "Sec-Fetch-Mode"), Some("navigate"));
    assert_eq!(field(&pairs, "Sec-Fetch-Dest"), Some("document"));
    // Spec §2.4: the header is delivered only when its value is true.
    assert_eq!(field(&pairs, "Sec-Fetch-User"), None);

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_navigation_without_initiator_is_none() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/page")).unwrap();
    // An address-bar navigation: the browser starts it, so there is no
    // initiator origin and Chrome reports `none`.
    let req = meta_request(url, FetchMetadata::new(
        Url::parse(&format!("http://127.0.0.1:{port}/page")).unwrap(),
        FetchDest::Document,
        FetchMode::Navigate,
    ));
    let resp = client.fetch_once(&req).expect("navigation succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    assert_eq!(field(&pairs, "Sec-Fetch-Site"), Some("none"));
    assert_eq!(field(&pairs, "Sec-Fetch-Mode"), Some("navigate"));
    assert_eq!(field(&pairs, "Sec-Fetch-Dest"), Some("document"));

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_script_subresource_same_origin() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/app.js")).unwrap();
    let req = meta_request(
        url.clone(),
        meta(
            url,
            Some(&format!("http://127.0.0.1:{port}")),
            FetchDest::Script,
            FetchMode::NoCors,
        ),
    );
    let resp = client.fetch_once(&req).expect("script fetch succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    assert_eq!(field(&pairs, "Sec-Fetch-Site"), Some("same-origin"));
    assert_eq!(field(&pairs, "Sec-Fetch-Mode"), Some("no-cors"));
    assert_eq!(field(&pairs, "Sec-Fetch-Dest"), Some("script"));
    // A subresource never carries user activation.
    assert_eq!(field(&pairs, "Sec-Fetch-User"), None);

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_fetch_has_empty_destination() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/api")).unwrap();
    // `fetch()` with no `init.destination`: Fetch's empty destination, which
    // serialises as the literal token `empty`.
    let req = meta_request(
        url.clone(),
        meta(
            url,
            Some(&format!("http://127.0.0.1:{port}")),
            FetchDest::Empty,
            FetchMode::Cors,
        ),
    );
    let resp = client.fetch_once(&req).expect("fetch succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    assert_eq!(field(&pairs, "Sec-Fetch-Site"), Some("same-origin"));
    assert_eq!(field(&pairs, "Sec-Fetch-Mode"), Some("cors"));
    assert_eq!(field(&pairs, "Sec-Fetch-Dest"), Some("empty"));

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_xhr_has_empty_destination() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/xhr")).unwrap();
    // XMLHttpRequest is `cors` mode with an empty destination, exactly like
    // `fetch()`.
    let req = meta_request(
        url.clone(),
        meta(
            url,
            Some(&format!("http://127.0.0.1:{port}")),
            FetchDest::Empty,
            FetchMode::Cors,
        ),
    );
    let resp = client.fetch_once(&req).expect("xhr succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    assert_eq!(field(&pairs, "Sec-Fetch-Mode"), Some("cors"));
    assert_eq!(field(&pairs, "Sec-Fetch-Dest"), Some("empty"));

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_image_subresource_no_cors() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/pixel.png")).unwrap();
    let req = meta_request(
        url.clone(),
        meta(
            url,
            Some(&format!("http://127.0.0.1:{port}")),
            FetchDest::Image,
            FetchMode::NoCors,
        ),
    );
    let resp = client.fetch_once(&req).expect("image fetch succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    assert_eq!(field(&pairs, "Sec-Fetch-Dest"), Some("image"));
    assert_eq!(field(&pairs, "Sec-Fetch-Mode"), Some("no-cors"));

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_same_site_when_only_the_port_differs() {
    // Two listeners on the same host: different ORIGINS (the port is part of
    // the origin) but the same SITE (the host is the registrable domain).
    let target = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = target.local_addr().expect("fixture address").port();
    let other = TcpListener::bind("127.0.0.1:0").expect("bind second fixture server");
    let other_port = other.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(target.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/api")).unwrap();
    let req = meta_request(
        url.clone(),
        meta(
            url,
            Some(&format!("http://127.0.0.1:{other_port}")),
            FetchDest::Empty,
            FetchMode::Cors,
        ),
    );
    let resp = client.fetch_once(&req).expect("fetch succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    assert_eq!(field(&pairs, "Sec-Fetch-Site"), Some("same-site"));

    drop(client);
    wakeup(&target);
    server.join().expect("fixture server exits");
    drop(other);
}

#[test]
fn h1_storage_access_sent_cross_site_when_credentialed() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/api")).unwrap();
    let req = meta_request(
        url,
        FetchMetadata::new(
            Url::parse(&format!("http://127.0.0.1:{port}/api")).unwrap(),
            FetchDest::Empty,
            FetchMode::Cors,
        )
        .with_initiator(Some(origin_of("https://example.com")))
        .with_storage_access(StorageAccess::None),
    )
    // KYVELIX-W188A: see `h1_navigation_cross_site_has_no_user_header` — the
    // LNA preflight is orthogonal to the `Sec-Fetch-Storage-Access` assertion
    // and is covered by `tests/lna_preflight.rs`.
    .with_skip_lna();
    let resp = client.fetch_once(&req).expect("fetch succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    assert_eq!(field(&pairs, "Sec-Fetch-Site"), Some("cross-site"));
    assert_eq!(field(&pairs, "Sec-Fetch-Storage-Access"), Some("none"));

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_storage_access_absent_when_not_credentialed() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/api")).unwrap();
    let req = meta_request(
        url.clone(),
        meta(
            url,
            Some(&format!("http://127.0.0.1:{port}")),
            FetchDest::Empty,
            FetchMode::Cors,
        ),
    );
    let resp = client.fetch_once(&req).expect("fetch succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    assert_eq!(field(&pairs, "Sec-Fetch-Storage-Access"), None);

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_no_metadata_means_no_sec_fetch_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
    let mut req = Request::get(url);
    req.headers.append("Accept", "*/*");
    let resp = client.fetch_once(&req).expect("GET succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    assert!(
        sec_fetch_fields(&pairs).is_empty(),
        "a request without Fetch Metadata must be byte-identical to the pre-W150A wire"
    );

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_sec_fetch_group_sits_between_accept_and_accept_encoding() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/app.js")).unwrap();
    let mut req = meta_request(
        url.clone(),
        meta(
            url,
            Some(&format!("http://127.0.0.1:{port}")),
            FetchDest::Script,
            FetchMode::NoCors,
        ),
    );
    // The neighbours Chrome puts the group between.
    req.headers.append("Accept-Encoding", "gzip, deflate, br");
    req.headers.append("Referer", format!("http://127.0.0.1:{port}/"));
    let resp = client.fetch_once(&req).expect("script fetch succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    let names: Vec<&str> = pairs.iter().map(|(n, _)| n.as_str()).collect();
    let accept_at = names.iter().position(|n| n.eq_ignore_ascii_case("accept")).expect("accept");
    let enc_at = names
        .iter()
        .position(|n| n.eq_ignore_ascii_case("accept-encoding"))
        .expect("accept-encoding");
    let referer_at = names.iter().position(|n| n.eq_ignore_ascii_case("referer")).expect("referer");
    for (n, _) in sec_fetch_fields(&pairs) {
        let at = names.iter().position(|x| x.eq_ignore_ascii_case(&n)).expect("field present");
        assert!(at > accept_at, "{n} must come after accept");
        assert!(at < enc_at, "{n} must come before accept-encoding");
        assert!(at < referer_at, "{n} must come before referer");
    }
    // And the group's own order is Chrome's: site, mode, user, dest.
    let group: Vec<String> = sec_fetch_fields(&pairs).into_iter().map(|(n, _)| n).collect();
    assert_eq!(group, vec!["Sec-Fetch-Site", "Sec-Fetch-Mode", "Sec-Fetch-Dest"]);

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_caller_supplied_sec_fetch_is_not_duplicated() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let server = recording_server(listener.try_clone().expect("clone listener"), Arc::clone(&heads), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/app.js")).unwrap();
    let mut req = meta_request(
        url.clone(),
        meta(
            url,
            Some(&format!("http://127.0.0.1:{port}")),
            FetchDest::Script,
            FetchMode::NoCors,
        ),
    );
    // A caller that already spelled one of them out keeps its own value.
    req.headers.append("Sec-Fetch-Dest", "font");
    let resp = client.fetch_once(&req).expect("script fetch succeeds");
    assert_eq!(resp.status, 200);

    let pairs = head_pairs(&only_head(&heads));
    assert_eq!(count(&pairs, "Sec-Fetch-Dest"), 1);
    assert_eq!(field(&pairs, "Sec-Fetch-Dest"), Some("font"));
    // The others are still injected.
    assert_eq!(field(&pairs, "Sec-Fetch-Site"), Some("same-origin"));

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

// ---------------------------------------------------------------------------
// Redirect chains
// ---------------------------------------------------------------------------

/// A redirect response pointing at `location`.
fn redirect_to(status: u16, location: &str) -> Response {
    let mut headers = Headers::new();
    headers.append("Location", location);
    Response {
        status,
        reason: "Found".into(),
        http_minor: 1,
        headers,
        body: Vec::new(),
        keep_alive: true,
    }
}

#[test]
fn redirect_chain_keeps_the_maximum_site_relation() {
    // Same-Origin → Cross-Site → Same-Origin: the final hop still reports
    // `cross-site`, because Chrome takes the maximum relation over the whole
    // URL chain (the spec's "break at the first cross-site URL").
    let first = Url::parse("https://example.com/a").unwrap();
    let mut req = Request::get(first.clone()).with_fetch_metadata(
        FetchMetadata::new(first, FetchDest::Document, FetchMode::Navigate)
            .with_initiator(Some(origin_of("https://example.com"))),
    );

    let hop = redirect_request(&req, &redirect_to(302, "https://other.example/b")).expect("hop 1");
    assert_eq!(hop.url.as_str(), "https://other.example/b");
    let head = String::from_utf8(hop.to_bytes().expect("serialize hop 1")).expect("utf8");
    assert_eq!(field(&head_pairs(&head), "Sec-Fetch-Site"), Some("cross-site"));

    let hop = redirect_request(&hop, &redirect_to(302, "https://example.com/c")).expect("hop 2");
    assert_eq!(hop.url.as_str(), "https://example.com/c");
    let head = String::from_utf8(hop.to_bytes().expect("serialize hop 2")).expect("utf8");
    assert_eq!(
        field(&head_pairs(&head), "Sec-Fetch-Site"),
        Some("cross-site"),
        "a chain that ever went cross-site keeps reporting cross-site"
    );
    // Destination and mode are properties of the request, not of the hop.
    assert_eq!(field(&head_pairs(&head), "Sec-Fetch-Dest"), Some("document"));
    assert_eq!(field(&head_pairs(&head), "Sec-Fetch-Mode"), Some("navigate"));
}

#[test]
fn redirect_chain_same_site_stays_same_site() {
    let first = Url::parse("https://example.com/a").unwrap();
    let mut req = Request::get(first.clone()).with_fetch_metadata(
        FetchMetadata::new(first, FetchDest::Document, FetchMode::Navigate)
            .with_initiator(Some(origin_of("https://example.com"))),
    );
    let hop = redirect_request(&req, &redirect_to(302, "https://www.example.com/b")).expect("hop");
    let head = String::from_utf8(hop.to_bytes().expect("serialize")).expect("utf8");
    assert_eq!(field(&head_pairs(&head), "Sec-Fetch-Site"), Some("same-site"));
}

#[test]
fn redirect_none_survives_the_chain() {
    let first = Url::parse("https://example.com/a").unwrap();
    let req = Request::get(first.clone()).with_fetch_metadata(FetchMetadata::new(
        first,
        FetchDest::Document,
        FetchMode::Navigate,
    ));
    let hop = redirect_request(&req, &redirect_to(302, "https://other.example/b")).expect("hop");
    let head = String::from_utf8(hop.to_bytes().expect("serialize")).expect("utf8");
    assert_eq!(field(&head_pairs(&head), "Sec-Fetch-Site"), Some("none"));
}

#[test]
fn redirect_downgrade_to_plain_http_drops_the_group() {
    // Chrome's `MaybeRemoveSecHeaders`: a hop that lands on a non-trustworthy
    // URL would never have had `sec-fetch-*` added, so anything the previous
    // hop put there has to go.
    let first = Url::parse("https://example.com/a").unwrap();
    let mut req = Request::get(first.clone()).with_fetch_metadata(
        FetchMetadata::new(first, FetchDest::Document, FetchMode::Navigate)
            .with_initiator(Some(origin_of("https://example.com")))
            .with_user_activation(true),
    );
    req.headers.append("Accept", "*/*");

    let before = String::from_utf8(req.to_bytes().expect("serialize")).expect("utf8");
    assert_eq!(field(&head_pairs(&before), "Sec-Fetch-Site"), Some("same-origin"));

    let hop = redirect_request(&req, &redirect_to(302, "http://example.com/b")).expect("hop");
    let head = String::from_utf8(hop.to_bytes().expect("serialize")).expect("utf8");
    assert!(
        sec_fetch_fields(&head_pairs(&head)).is_empty(),
        "a downgrade to a non-trustworthy URL must not carry Sec-Fetch-*"
    );
}

// ---------------------------------------------------------------------------
// Serializer matrix (no network)
// ---------------------------------------------------------------------------

fn head_of(req: &Request) -> Vec<(String, String)> {
    let bytes = req.to_bytes().expect("serialize request");
    let text = String::from_utf8(bytes).expect("utf8 request");
    head_pairs(&text)
}

#[test]
fn serializer_emits_chrome_casing_and_order() {
    let url = Url::parse("https://example.com/a").unwrap();
    let req = meta_request(
        url.clone(),
        FetchMetadata::new(url, FetchDest::Document, FetchMode::Navigate)
            .with_initiator(Some(origin_of("https://example.com")))
            .with_user_activation(true)
            .with_storage_access(StorageAccess::None),
    );
    let pairs = head_of(&req);
    let group: Vec<String> = sec_fetch_fields(&pairs).into_iter().map(|(n, _)| n).collect();
    // Chrome's h1 casing, and Chrome's wire order (site, mode, user, dest,
    // storage-access) — NOT the spec's append order (dest, mode, site, user).
    assert_eq!(
        group,
        vec![
            "Sec-Fetch-Site",
            "Sec-Fetch-Mode",
            "Sec-Fetch-User",
            "Sec-Fetch-Dest",
            "Sec-Fetch-Storage-Access",
        ]
    );
    assert_eq!(field(&pairs, "Sec-Fetch-User"), Some("?1"));
    assert_eq!(field(&pairs, "Sec-Fetch-Storage-Access"), Some("none"));
}

#[test]
fn serializer_skips_the_group_for_non_trustworthy_urls() {
    let url = Url::parse("http://example.com/a").unwrap();
    let req = meta_request(
        url.clone(),
        meta(url, Some("http://example.com"), FetchDest::Empty, FetchMode::Cors),
    );
    assert!(sec_fetch_fields(&head_of(&req)).is_empty());
}

#[test]
fn serializer_keeps_the_group_for_loopback_http() {
    // Loopback is potentially trustworthy, so a plain-http request to
    // 127.0.0.1 DOES carry the headers — which is what the WPT fixture server
    // sees, and what Chrome does.
    let url = Url::parse("http://127.0.0.1:8000/a").unwrap();
    let req = meta_request(
        url.clone(),
        meta(url, Some("http://127.0.0.1:8000"), FetchDest::Empty, FetchMode::Cors),
    );
    let pairs = head_of(&req);
    assert_eq!(field(&pairs, "Sec-Fetch-Site"), Some("same-origin"));
    assert_eq!(field(&pairs, "Sec-Fetch-Mode"), Some("cors"));
    assert_eq!(field(&pairs, "Sec-Fetch-Dest"), Some("empty"));
}

#[test]
fn serializer_site_matrix() {
    let cases: &[(&str, &str, &str)] = &[
        // (initiator, request url, expected Sec-Fetch-Site)
        ("https://example.com", "https://example.com/a", "same-origin"),
        ("https://example.com", "https://example.com:8443/a", "same-site"),
        ("https://example.com", "https://www.example.com/a", "same-site"),
        ("https://example.com", "https://example.org/a", "cross-site"),
        // Cross-scheme is cross-site — but it is only OBSERVABLE when both
        // sides are potentially trustworthy, because the whole group is
        // skipped for a non-trustworthy request URL (see
        // `serializer_skips_the_group_for_non_trustworthy_urls`). Loopback
        // plain-http qualifies, so this pair shows the rule.
        ("http://127.0.0.1:8000", "https://127.0.0.1:9000/a", "cross-site"),
        ("https://a.example.co.uk", "https://b.example.co.uk/a", "same-site"),
        ("https://example.co.uk", "https://other.co.uk/a", "cross-site"),
        ("https://alice.github.io", "https://evil.github.io/a", "cross-site"),
        // `.test` is not a public suffix, so the unknown-registry default
        // (last two labels) applies — which is what real WPT relies on.
        ("https://web-platform.test", "https://www1.web-platform.test/a", "same-site"),
        ("https://web-platform.test", "https://not-web-platform.test/a", "cross-site"),
    ];
    for (initiator, target, expected) in cases {
        let url = Url::parse(target).unwrap();
        let req = meta_request(
            url.clone(),
            meta(url, Some(initiator), FetchDest::Empty, FetchMode::Cors),
        );
        let pairs = head_of(&req);
        assert_eq!(
            field(&pairs, "Sec-Fetch-Site"),
            Some(*expected),
            "initiator {initiator} -> {target}"
        );
    }
}

#[test]
fn serializer_dest_matrix() {
    let cases: &[(FetchDest, &str)] = &[
        (FetchDest::Empty, "empty"),
        (FetchDest::Document, "document"),
        (FetchDest::Script, "script"),
        (FetchDest::Style, "style"),
        (FetchDest::Image, "image"),
        (FetchDest::Font, "font"),
        (FetchDest::Iframe, "iframe"),
        (FetchDest::Frame, "frame"),
        (FetchDest::Json, "json"),
        (FetchDest::Manifest, "manifest"),
        (FetchDest::Audio, "audio"),
        (FetchDest::Video, "video"),
        (FetchDest::Track, "track"),
        (FetchDest::Worker, "worker"),
        (FetchDest::ServiceWorker, "serviceworker"),
        (FetchDest::SharedWorker, "sharedworker"),
        (FetchDest::Embed, "embed"),
        (FetchDest::Object, "object"),
        (FetchDest::Report, "report"),
        (FetchDest::Xslt, "xslt"),
        (FetchDest::WebBundle, "webbundle"),
        (FetchDest::WebIdentity, "webidentity"),
        (FetchDest::CompressionDictionary, "compression-dictionary"),
        (FetchDest::SpeculationRules, "speculationrules"),
        (FetchDest::Text, "text"),
    ];
    for (dest, wire) in cases {
        let url = Url::parse("https://example.com/a").unwrap();
        let req = meta_request(
            url.clone(),
            meta(url, Some("https://example.com"), *dest, FetchMode::NoCors),
        );
        assert_eq!(field(&head_of(&req), "Sec-Fetch-Dest"), Some(*wire));
    }
}

#[test]
fn serializer_mode_matrix() {
    let cases: &[(FetchMode, &str)] = &[
        (FetchMode::Cors, "cors"),
        (FetchMode::NoCors, "no-cors"),
        (FetchMode::Navigate, "navigate"),
        (FetchMode::SameOrigin, "same-origin"),
        (FetchMode::WebSocket, "websocket"),
    ];
    for (mode, wire) in cases {
        let url = Url::parse("https://example.com/a").unwrap();
        let req = meta_request(
            url.clone(),
            meta(url, Some("https://example.com"), FetchDest::Empty, *mode),
        );
        assert_eq!(field(&head_of(&req), "Sec-Fetch-Mode"), Some(*wire));
    }
}

#[test]
fn serializer_user_header_only_for_activated_navigation() {
    let url = Url::parse("https://example.com/").unwrap();
    // Navigation without activation: absent.
    let req = meta_request(
        url.clone(),
        meta(url.clone(), Some("https://example.com"), FetchDest::Document, FetchMode::Navigate),
    );
    assert_eq!(field(&head_of(&req), "Sec-Fetch-User"), None);

    // Navigation with activation: `?1`.
    let req = meta_request(
        url.clone(),
        FetchMetadata::new(url.clone(), FetchDest::Document, FetchMode::Navigate)
            .with_initiator(Some(origin_of("https://example.com")))
            .with_user_activation(true),
    );
    assert_eq!(field(&head_of(&req), "Sec-Fetch-User"), Some("?1"));

    // A subresource with the flag set: still absent (Chrome only ever carries
    // activation on navigations).
    let req = meta_request(
        url,
        FetchMetadata::new(
            Url::parse("https://example.com/a").unwrap(),
            FetchDest::Script,
            FetchMode::NoCors,
        )
        .with_initiator(Some(origin_of("https://example.com")))
        .with_user_activation(true),
    );
    assert_eq!(field(&head_of(&req), "Sec-Fetch-User"), None);
}

#[test]
fn serializer_storage_access_matrix() {
    let url = Url::parse("https://example.com/a").unwrap();
    for (status, wire) in [
        (StorageAccess::None, "none"),
        (StorageAccess::Inactive, "inactive"),
        (StorageAccess::Active, "active"),
    ] {
        let req = meta_request(
            url.clone(),
            FetchMetadata::new(url.clone(), FetchDest::Empty, FetchMode::Cors)
                .with_initiator(Some(origin_of("https://example.com")))
                .with_storage_access(status),
        );
        assert_eq!(field(&head_of(&req), "Sec-Fetch-Storage-Access"), Some(wire));
    }
}

#[test]
fn serializer_group_lands_after_the_request_line_and_host() {
    let url = Url::parse("https://example.com/a").unwrap();
    let req = meta_request(
        url.clone(),
        meta(url, Some("https://example.com"), FetchDest::Script, FetchMode::NoCors),
    );
    let bytes = req.to_bytes().expect("serialize");
    let text = String::from_utf8(bytes).expect("utf8");
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("GET "), "request line first: {:?}", lines[0]);
    assert_eq!(lines[1], "Host: example.com", "Host second");
    // The request target is origin-form and the authority is untouched by the
    // metadata group.
    assert!(
        lines[0].contains(&request_target(&Url::parse("https://example.com/a").unwrap())),
        "origin-form path preserved: {:?}",
        lines[0]
    );
    assert_eq!(
        lines[1],
        format!("Host: {}", host_header(&Url::parse("https://example.com/a").unwrap()).unwrap())
    );
}