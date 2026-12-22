//! KYVELIX-W188A: Local Network Access (LNA) preflight on the real response
//! path.
//!
//! The unit tests in `src/lna.rs` prove the address-space table and the
//! decision function. This file proves the **wiring**: a real [`Client`]
//! fetch against a loopback fixture server, with a Fetch Metadata initiator in
//! the *public* address space — the one shape the LNA rule applies to.
//!
//! The fixture server records every request head it sees, so each test can
//! assert both halves of the contract:
//!
//! * that an `OPTIONS` preflight really went out, with
//!   `Access-Control-Request-Local-Network: true` (and the legacy
//!   `Access-Control-Request-Private-Network: true`) and the initiator's
//!   `Origin`;
//! * that the fetch only proceeds when the preflight came back with
//!   `Access-Control-Allow-Local-Network: true`, and fails with
//!   [`NetError::BlockedByLna`] otherwise.
//!
//! The initiators are IP literals on purpose: `203.0.113.0/24` is RFC 5737
//! documentation space, which the address-space table classifies as `public`
//! without a DNS lookup, so the tests are deterministic on a host with no
//! route to the internet.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use net::error::NetError;
use net::fetch_metadata::{FetchDest, FetchMetadata, FetchMode, Origin};
use net::{Client, ClientConfig, Request};
use url::Url;

/// How long the fixture server blocks on a read before giving up.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the fixture server keeps accepting before giving up.
const SERVER_TIMEOUT: Duration = Duration::from_secs(30);

/// A **public** initiator: RFC 5737 TEST-NET-3 documentation space. Globally
/// routable as far as the address-space table is concerned, and it needs no
/// DNS to classify — which is what makes these tests hermetic.
const PUBLIC_INITIATOR: &str = "http://203.0.113.1/";

/// A **private** initiator (RFC 1918): local-to-local, which the spec allows
/// without a preflight.
const PRIVATE_INITIATOR: &str = "http://10.0.0.5/";

/// The body the fixture serves for a plain `GET`.
const SECRET: &[u8] = b"router-admin-config";

// ---------------------------------------------------------------------------
// The fixture server
// ---------------------------------------------------------------------------

/// How the fixture answers an LNA preflight.
#[derive(Debug, Clone, Copy)]
enum Preflight {
    /// `200` + `Access-Control-Allow-Local-Network: true` — access granted.
    Allow,
    /// `200` + the legacy `Access-Control-Allow-Private-Network: true`.
    AllowLegacy,
    /// `200` with no allow header at all — the silent refusal.
    Silent,
    /// `200` + `Access-Control-Allow-Local-Network: false`.
    Refuse,
    /// `403` + the allow header — a refusal whatever the headers say.
    Forbidden,
}

/// A loopback fixture server that records every request head it serves.
struct Fixture {
    port: u16,
    /// One entry per served request: the full request head.
    seen: Arc<Mutex<Vec<String>>>,
    handle: thread::JoinHandle<()>,
}

impl Fixture {
    /// Bind, spawn, and serve exactly `expected` requests.
    fn spawn(mode: Preflight, expected: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
        let port = listener.local_addr().expect("fixture address").port();
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&seen);
        let handle = thread::spawn(move || {
            listener.set_nonblocking(true).ok();
            let deadline = Instant::now() + SERVER_TIMEOUT;
            let mut served = 0usize;
            while served < expected && Instant::now() < deadline {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(2));
                    continue;
                };
                stream.set_nonblocking(false).ok();
                stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
                let mut buf: Vec<u8> = Vec::new();
                let Some(head) = read_request(&mut stream, &mut buf) else {
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                };
                if let Ok(mut slot) = recorder.lock() {
                    slot.push(head.clone());
                }
                let is_preflight = head.starts_with("OPTIONS ");
                let body = if is_preflight {
                    Vec::new()
                } else {
                    SECRET.to_vec()
                };
                let mut resp = String::from("HTTP/1.1 200 OK\r\n");
                if is_preflight {
                    match mode {
                        Preflight::Allow => {
                            resp.push_str("Access-Control-Allow-Local-Network: true\r\n")
                        }
                        Preflight::AllowLegacy => {
                            resp.push_str("Access-Control-Allow-Private-Network: true\r\n")
                        }
                        Preflight::Silent => {}
                        Preflight::Refuse => {
                            resp.push_str("Access-Control-Allow-Local-Network: false\r\n")
                        }
                        Preflight::Forbidden => {
                            resp = String::from("HTTP/1.1 403 Forbidden\r\n");
                            resp.push_str("Access-Control-Allow-Local-Network: true\r\n");
                        }
                    }
                } else {
                    // `text/plain` is not a CORB/ORB-protected MIME type, so
                    // the W166A response path lets it through untouched and
                    // this file stays about LNA alone.
                    resp.push_str("Content-Type: text/plain\r\n");
                }
                resp.push_str(&format!("Content-Length: {}\r\n", body.len()));
                resp.push_str("Connection: close\r\n\r\n");
                if stream.write_all(resp.as_bytes()).is_err() || stream.write_all(&body).is_err() {
                    continue;
                }
                let _ = stream.shutdown(Shutdown::Both);
                served += 1;
            }
        });
        Self { port, seen, handle }
    }

    fn url(&self, path: &str) -> Url {
        Url::parse(&format!("http://127.0.0.1:{}{path}", self.port)).unwrap()
    }

    /// Every request head served so far, in arrival order.
    fn heads(&self) -> Vec<String> {
        self.seen.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// How many of the served requests were LNA preflights.
    fn preflights(&self) -> usize {
        self.heads()
            .iter()
            .filter(|h| h.starts_with("OPTIONS "))
            .count()
    }

    /// The first preflight head, or `None` when none was sent.
    fn first_preflight(&self) -> Option<String> {
        self.heads().into_iter().find(|h| h.starts_with("OPTIONS "))
    }

    fn join(self) {
        let Self { handle, .. } = self;
        handle.join().expect("fixture server exits");
    }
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

// ---------------------------------------------------------------------------
// Request construction
// ---------------------------------------------------------------------------

/// A cross-origin `no-cors` request from `initiator` — the shape the LNA rule
/// applies to (a public initiator reaching a local target).
fn lna_request(url: Url, initiator: &str) -> Request {
    let mut req = Request::get(url.clone());
    let meta = FetchMetadata::new(url, FetchDest::Empty, FetchMode::NoCors)
        .with_initiator(Origin::from_url(&Url::parse(initiator).unwrap()));
    req.fetch_metadata = Some(meta);
    req
}

/// The request line of a recorded head (`OPTIONS /secret HTTP/1.1`).
fn request_line(head: &str) -> &str {
    head.lines().next().unwrap_or("")
}

/// A header value out of a recorded head.
fn head_field(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|l| {
        let (n, v) = l.split_once(':')?;
        n.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
    })
}

// ---------------------------------------------------------------------------
// The preflight goes out, and its shape is Chrome's
// ---------------------------------------------------------------------------

#[test]
fn public_to_local_sends_the_lna_preflight() {
    // One OPTIONS + one GET.
    let fixture = Fixture::spawn(Preflight::Allow, 2);
    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let req = lna_request(fixture.url("/secret"), PUBLIC_INITIATOR);
    let resp = client
        .fetch_once(&req)
        .unwrap_or_else(|e| panic!("the preflight granted access, so the fetch must succeed: {e}"));
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, SECRET);
    drop(client);

    let heads = fixture.heads();
    assert_eq!(
        heads.len(),
        2,
        "exactly one preflight and one fetch: {heads:?}"
    );
    let pre = fixture.first_preflight().expect("a preflight was sent");
    assert_eq!(request_line(&pre), "OPTIONS /secret HTTP/1.1");
    assert_eq!(
        head_field(&pre, "Access-Control-Request-Local-Network").as_deref(),
        Some("true"),
        "the current LNA spelling must be on the wire"
    );
    assert_eq!(
        head_field(&pre, "Access-Control-Request-Private-Network").as_deref(),
        Some("true"),
        "the legacy Private Network Access spelling must be on the wire too"
    );
    assert_eq!(
        head_field(&pre, "Origin").as_deref(),
        Some("http://203.0.113.1"),
        "the initiator's origin is what the target's allow-list matches"
    );
    fixture.join();
}

#[test]
fn the_legacy_allow_header_also_grants_access() {
    let fixture = Fixture::spawn(Preflight::AllowLegacy, 2);
    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let req = lna_request(fixture.url("/secret"), PUBLIC_INITIATOR);
    let resp = client
        .fetch_once(&req)
        .unwrap_or_else(|e| panic!("the legacy allow header must grant access: {e}"));
    assert_eq!(resp.body, SECRET);
    drop(client);
    assert_eq!(fixture.preflights(), 1);
    fixture.join();
}

// ---------------------------------------------------------------------------
// A refusal blocks the fetch
// ---------------------------------------------------------------------------

/// Every way a target can refuse, and the error the caller observes.
fn assert_blocked(mode: Preflight) {
    let fixture = Fixture::spawn(mode, 1);
    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let req = lna_request(fixture.url("/secret"), PUBLIC_INITIATOR);
    let err = client
        .fetch_once(&req)
        .expect_err("a refused preflight must block the fetch");
    assert!(
        matches!(err, NetError::BlockedByLna),
        "expected BlockedByLna, got {err:?}"
    );
    drop(client);
    // The preflight went out; the fetch itself never did.
    assert_eq!(
        fixture.heads().len(),
        1,
        "only the preflight reached the wire"
    );
    fixture.join();
}

#[test]
fn a_preflight_without_the_allow_header_blocks() {
    assert_blocked(Preflight::Silent);
}

#[test]
fn a_preflight_that_refuses_explicitly_blocks() {
    assert_blocked(Preflight::Refuse);
}

#[test]
fn a_forbidden_preflight_blocks_even_with_the_allow_header() {
    assert_blocked(Preflight::Forbidden);
}

// ---------------------------------------------------------------------------
// The gates: when no preflight is required at all
// ---------------------------------------------------------------------------

/// Every gate must let the fetch through with NO preflight on the wire.
fn assert_gate_passes(initiator: Option<&str>) {
    let fixture = Fixture::spawn(Preflight::Silent, 1);
    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = fixture.url("/secret");
    let req = match initiator {
        Some(init) => lna_request(url, init),
        None => Request::get(url),
    };
    let resp = client.fetch_once(&req).unwrap_or_else(|e| {
        panic!("no preflight is required here, so the fetch must succeed: {e}")
    });
    assert_eq!(resp.body, SECRET);
    drop(client);
    assert_eq!(
        fixture.preflights(),
        0,
        "no OPTIONS may be sent: {:?}",
        fixture.heads()
    );
    fixture.join();
}

#[test]
fn a_request_with_no_initiator_is_never_preflighted() {
    // The `Request` default: a browser-initiated request (address-bar
    // navigation, download) is exempt from LNA outright.
    assert_gate_passes(None);
}

#[test]
fn a_same_origin_initiator_is_never_preflighted() {
    // The initiator IS the fixture origin.
    let fixture = Fixture::spawn(Preflight::Silent, 1);
    let url = fixture.url("/secret");
    let origin = format!("http://127.0.0.1:{}", fixture.port);
    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let req = lna_request(url, &origin);
    let resp = client
        .fetch_once(&req)
        .unwrap_or_else(|e| panic!("same-origin must never preflight: {e}"));
    assert_eq!(resp.body, SECRET);
    drop(client);
    assert_eq!(fixture.preflights(), 0);
    fixture.join();
}

#[test]
fn a_local_initiator_is_never_preflighted() {
    // Local → local is the case the spec allows: a page already served from
    // the private network may talk to its neighbours.
    assert_gate_passes(Some(PRIVATE_INITIATOR));
}

#[test]
fn an_unresolvable_public_initiator_fails_open() {
    // The design decision that keeps the engine's existing net suite (and
    // every pre-W188A caller) behaving exactly as it did: a public initiator
    // whose hostname resolves to nothing cannot be classified, so no
    // preflight is sent. The name could not be connected to either, so the
    // page never sees a response either way.
    let fixture = Fixture::spawn(Preflight::Silent, 1);
    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let req = lna_request(fixture.url("/secret"), "http://initiator.example/");
    let resp = client
        .fetch_once(&req)
        .unwrap_or_else(|e| panic!("an unclassifiable initiator must fail open: {e}"));
    assert_eq!(resp.body, SECRET);
    drop(client);
    assert_eq!(fixture.preflights(), 0, "no OPTIONS may be sent");
    fixture.join();
}

#[test]
fn skip_lna_bypasses_the_preflight() {
    // The CDP-driven bypass: the embedding already made the policy decision.
    let fixture = Fixture::spawn(Preflight::Silent, 1);
    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let req = lna_request(fixture.url("/secret"), PUBLIC_INITIATOR).with_skip_lna();
    let resp = client
        .fetch_once(&req)
        .unwrap_or_else(|e| panic!("skip_lna must bypass the preflight: {e}"));
    assert_eq!(resp.body, SECRET);
    drop(client);
    assert_eq!(fixture.preflights(), 0);
    fixture.join();
}

// ---------------------------------------------------------------------------
// Per-hop enforcement
// ---------------------------------------------------------------------------

#[test]
fn every_redirect_hop_is_preflighted() {
    // A redirect from a local target to another local target is a fresh
    // request: the preflight is per-hop, not per-navigation.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&seen);
    let handle = thread::spawn(move || {
        listener.set_nonblocking(true).ok();
        let deadline = Instant::now() + SERVER_TIMEOUT;
        let mut served = 0usize;
        while served < 4 && Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(2));
                continue;
            };
            stream.set_nonblocking(false).ok();
            stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
            let mut buf: Vec<u8> = Vec::new();
            let Some(head) = read_request(&mut stream, &mut buf) else {
                let _ = stream.shutdown(Shutdown::Both);
                continue;
            };
            if let Ok(mut slot) = recorder.lock() {
                slot.push(head.clone());
            }
            let is_preflight = head.starts_with("OPTIONS ");
            let path = request_line(&head)
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .to_string();
            let mut resp = String::new();
            let mut body: Vec<u8> = Vec::new();
            if is_preflight {
                resp.push_str("HTTP/1.1 200 OK\r\n");
                resp.push_str("Access-Control-Allow-Local-Network: true\r\n");
            } else if path == "/redirect" {
                resp.push_str("HTTP/1.1 302 Found\r\n");
                resp.push_str(&format!("Location: /secret\r\n"));
            } else {
                resp.push_str("HTTP/1.1 200 OK\r\n");
                resp.push_str("Content-Type: text/plain\r\n");
                body = SECRET.to_vec();
            }
            resp.push_str(&format!("Content-Length: {}\r\n", body.len()));
            resp.push_str("Connection: close\r\n\r\n");
            if stream.write_all(resp.as_bytes()).is_err() || stream.write_all(&body).is_err() {
                continue;
            }
            let _ = stream.shutdown(Shutdown::Both);
            served += 1;
        }
    });

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let req = lna_request(
        Url::parse(&format!("http://127.0.0.1:{port}/redirect")).unwrap(),
        PUBLIC_INITIATOR,
    );
    let (resp, chain) = client
        .fetch(req)
        .unwrap_or_else(|e| panic!("the redirect chain must be granted access: {e}"));
    assert_eq!(resp.body, SECRET);
    assert_eq!(chain.len(), 1, "one redirect hop was followed");
    drop(client);
    handle.join().expect("fixture server exits");

    let heads = seen.lock().map(|s| s.clone()).unwrap_or_default();
    let lines: Vec<&str> = heads.iter().map(|h| request_line(h)).collect();
    assert_eq!(
        lines,
        vec![
            "OPTIONS /redirect HTTP/1.1",
            "GET /redirect HTTP/1.1",
            "OPTIONS /secret HTTP/1.1",
            "GET /secret HTTP/1.1",
        ],
        "each hop is preflighted before it is fetched"
    );
}
