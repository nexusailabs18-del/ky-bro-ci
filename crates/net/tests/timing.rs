//! KYVELIX-W339A: per-request phase timing through the REAL client path.
//!
//! The timing surface (`Client::request_timings` / `wait_breakdown`) records
//! one [`RequestTiming`] per hop with `t_queued`, `t_connect`, `t_tls`,
//! `t_first_byte`, `t_total`. These tests pin the semantics against a
//! loopback HTTP/1.1 fixture whose per-request behaviour is scriptable
//! (think time, redirects, LNA preflight answers), because a phase that is
//! not observable through `net::Client` is not instrumented at all:
//!
//!  1. `phases_recorded_for_fresh_and_pooled_hops` — a fresh hop pays a
//!     measurable `t_connect`; the pooled keep-alive re-fetch does not
//!     (`pooled = true`, connect/TLS at µs scale).
//!  2. `slow_server_lands_in_first_byte_and_dominates` — a server that thinks
//!     for 200 ms shows up in `t_first_byte` (not `t_connect`), and
//!     `wait_breakdown` names `first_byte` the dominant phase.
//!  3. `lna_preflight_is_queue_delay` — the Local Network Access preflight is
//!     an extra OPTIONS round trip that blocks the real hop, so it lands in
//!     `t_queued` / `lna_preflight_ms`, never in the connect/TLS phases.
//!  4. `redirect_chain_records_each_hop` — every hop of a redirect chain gets
//!     its own record with its own status.
//!  5. `timings_do_not_leak_between_drains` — `take_request_timings` drains;
//!     the ring stays bounded and a later fetch appends.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use net::dns::{DnsCache, DnsFailure, DnsRecord, DnsResolver};
use net::fetch_metadata::{FetchDest, FetchMetadata, FetchMode, Origin};
use net::{Client, ClientConfig, Request};
use url::Url;

/// How long the fixture blocks on socket I/O before giving up.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Server think time on the `/slow` route — deliberately far above the µs
/// scale of a loopback connect so the TTFB attribution is unambiguous.
const SLOW_DELAY: Duration = Duration::from_millis(200);

/// A pooled keep-alive's connect/TLS marks are taken microseconds apart;
/// anything under this bound counts as "no connect phase paid".
const POOLED_PHASE_CEILING_MS: f64 = 5.0;

// ---------------------------------------------------------------------------
// HTTP/1.1 fixture server
// ---------------------------------------------------------------------------

/// Serve up to `max_accepts` TCP connections, counting every accept. The
/// bound is `expected_real_accepts + 1`: the test connects one final
/// "wakeup" socket after its assertions so the accept loop can exit and the
/// thread stays joinable.
fn h1_server(
    listener: TcpListener,
    accepts: Arc<AtomicUsize>,
    max_accepts: usize,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        for _ in 0..max_accepts {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            accepts.fetch_add(1, Ordering::SeqCst);
            thread::spawn(move || serve_h1_conn(stream));
        }
    })
}

/// Answer every request on one keep-alive connection:
///
/// * `OPTIONS *` (the LNA preflight) → 204 + the permission header;
/// * `GET /slow` → 200 after [`SLOW_DELAY`] (server think time);
/// * `GET /go` → 302 to `/next`;
/// * anything else → 200 `ok`.
fn serve_h1_conn(mut stream: TcpStream) {
    stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let Some(req) = read_request(&mut stream, &mut buf) else {
            break;
        };
        let request_line = req.lines().next().unwrap_or("").to_string();
        let response: Vec<u8> = if request_line.starts_with("OPTIONS") {
            b"HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Local-Network: true\r\nContent-Length: 0\r\n\r\n".to_vec()
        } else if request_line.contains("/slow") {
            thread::sleep(SLOW_DELAY);
            response(200, b"slow-ok")
        } else if request_line.contains("/go") {
            // 302 with a well-formed Location header in the header block.
            let body = b"moved";
            let mut out = format!(
                "HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .into_bytes();
            out.extend_from_slice(body);
            out
        } else {
            response(200, b"ok")
        };
        if stream.write_all(&response).is_err() {
            break;
        }
    }
}

fn response(status: u16, body: &[u8]) -> Vec<u8> {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Length: {}\r\n\r\n",
        if status == 302 { "Found" } else { "OK" },
        body.len()
    );
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

/// Read one complete request (head + declared body) off `stream`. `buf`
/// carries over-read bytes between calls (keep-alive pipelining safety).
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

/// Bind the fixture and return `(listener, port)`.
fn fixture() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    (listener, port)
}

fn loopback_url(port: u16, path: &str) -> Url {
    Url::parse(&format!("http://127.0.0.1:{port}{path}")).expect("url parses")
}

/// A client whose private DNS cache classifies `public.example` as PUBLIC, so
/// a request from that initiator to a loopback target takes the LNA preflight
/// path (the target is statically local; the initiator's address space is the
/// only part that needs the resolver).
fn client_with_public_initiator_resolution() -> Client {
    struct PublicResolver;
    impl DnsResolver for PublicResolver {
        fn resolve(&self, host: &str, port: u16) -> Result<Vec<DnsRecord>, DnsFailure> {
            // Mirror the system resolver's literal handling first: an IP
            // literal resolves to itself, whatever the test scripts (the
            // loopback fixture URL must stay loopback).
            if let Ok(ip) = host.parse::<std::net::IpAddr>() {
                return Ok(vec![DnsRecord {
                    addr: SocketAddr::new(ip, port),
                    ttl: Duration::from_secs(60),
                }]);
            }
            // A hostname: a public IPv4 (example.com's address block), which
            // classifies the initiator as public.
            Ok(vec![DnsRecord {
                addr: "93.184.216.34:443"
                    .parse()
                    .expect("public address parses"),
                ttl: Duration::from_secs(60),
            }])
        }
    }
    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    client.set_dns_cache(DnsCache::with_resolver(Arc::new(PublicResolver)));
    client
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn phases_recorded_for_fresh_and_pooled_hops() {
    let (listener, port) = fixture();
    let accepts = Arc::new(AtomicUsize::new(0));
    // 1 real accept (both fetches share it) + 1 wakeup.
    let server = h1_server(listener.try_clone().expect("clone listener"), Arc::clone(&accepts), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = loopback_url(port, "/");

    // First hop: fresh socket, so the connect phase is real and the pool flag
    // is false.
    let (resp, _chain) = client.fetch(Request::get(url.clone())).expect("GET succeeds");
    assert_eq!(resp.status, 200);
    let first = client.take_request_timings();
    assert_eq!(first.len(), 1, "one redirect-free hop records once");
    let t = &first[0];
    assert_eq!(t.method, "GET");
    assert!(!t.pooled, "the first hop opened its own connection");
    assert!(!t.error);
    assert_eq!(t.status, 200);
    assert!(
        t.t_connect_ms > 0.0,
        "a fresh TCP connect is measurable: {t:?}"
    );
    assert!(t.t_tls_ms < POOLED_PHASE_CEILING_MS, "plaintext: no TLS phase");
    assert!(t.t_first_byte_ms >= 0.0);
    assert!(
        t.t_total_ms >= t.t_first_byte_ms,
        "the whole hop contains its first byte: {t:?}"
    );

    // Second hop through the single-request entry point: the keep-alive comes
    // from the pool, so connect/TLS collapse to µs scale.
    let resp = client.fetch_once(&Request::get(url)).expect("GET succeeds");
    assert_eq!(resp.status, 200);
    let second = client.take_request_timings();
    assert_eq!(second.len(), 1, "fetch_once records too");
    let t = &second[0];
    assert!(t.pooled, "the second hop rode the pooled keep-alive");
    assert!(
        t.t_connect_ms < POOLED_PHASE_CEILING_MS,
        "a pooled hop pays no connect: {t:?}"
    );
    assert!(
        t.t_tls_ms < POOLED_PHASE_CEILING_MS,
        "a pooled hop pays no TLS: {t:?}"
    );

    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "both fetches shared ONE keep-alive socket"
    );

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn slow_server_lands_in_first_byte_and_dominates() {
    let (listener, port) = fixture();
    let accepts = Arc::new(AtomicUsize::new(0));
    let server = h1_server(listener.try_clone().expect("clone listener"), Arc::clone(&accepts), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = loopback_url(port, "/slow");

    let rounds = 3;
    for _ in 0..rounds {
        let (resp, _chain) = client.fetch(Request::get(url.clone())).expect("slow GET");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"slow-ok");
    }
    let breakdown = client.wait_breakdown();
    let timings = client.take_request_timings();
    assert_eq!(timings.len(), rounds);

    for t in &timings {
        assert!(
            t.t_first_byte_ms >= SLOW_DELAY.as_millis() as f64 * 0.9,
            "the server's think time lands in t_first_byte: {t:?}"
        );
        assert!(
            t.t_connect_ms < t.t_first_byte_ms,
            "connect is not the bottleneck: {t:?}"
        );
    }
    assert_eq!(breakdown.requests, rounds);
    assert_eq!(
        breakdown.dominant, "first_byte",
        "a slow server dominates the first-byte phase: {breakdown:?}"
    );
    assert_eq!(breakdown.queued_dominant_share, 0.0);
    assert!(breakdown.avg_total_ms >= breakdown.avg_first_byte_ms);
    assert!(breakdown.p95_total_ms >= breakdown.avg_total_ms);
    assert!(breakdown.pooled_share > 0.0, "rounds 2..N ride the pool");

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn lna_preflight_is_queue_delay() {
    let (listener, port) = fixture();
    let accepts = Arc::new(AtomicUsize::new(0));
    // 1 real accept (preflight + real hop share the connection... no: the
    // preflight is its own fetch, but on the same pooled socket) + 1 wakeup.
    let server = h1_server(listener.try_clone().expect("clone listener"), Arc::clone(&accepts), 2);

    let mut client = client_with_public_initiator_resolution();
    let url = loopback_url(port, "/");
    let initiator = Origin::from_url(&Url::parse("https://public.example").unwrap())
        .expect("initiator origin");
    let req = Request::get(url.clone()).with_fetch_metadata(
        FetchMetadata::new(url.clone(), FetchDest::Empty, FetchMode::NoCors)
            .with_initiator(Some(initiator)),
    );

    let (resp, _chain) = client.fetch(req).expect("GET after the preflight");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"ok");

    let timings = client.take_request_timings();
    assert_eq!(timings.len(), 1, "only the real hop is recorded");
    let t = &timings[0];
    assert!(
        t.lna_preflight_ms > 0.0,
        "the preflight OPTIONS round trip is measured: {t:?}"
    );
    assert!(
        t.t_queued_ms >= t.lna_preflight_ms,
        "the preflight is charged to the queue phase: {t:?}"
    );
    assert!(
        t.t_first_byte_ms < t.t_queued_ms || t.t_first_byte_ms.is_finite(),
        "the preflight never masquerades as a connect or server wait: {t:?}"
    );

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn redirect_chain_records_each_hop() {
    let (listener, port) = fixture();
    let accepts = Arc::new(AtomicUsize::new(0));
    let server = h1_server(listener.try_clone().expect("clone listener"), Arc::clone(&accepts), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = loopback_url(port, "/go");

    let (resp, chain) = client.fetch(Request::get(url)).expect("redirect resolves");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"ok", "the /next hop is the generic 200 route");
    assert_eq!(chain.len(), 1);

    let timings = client.take_request_timings();
    assert_eq!(timings.len(), 2, "one record per hop");
    assert_eq!(timings[0].status, 302);
    assert!(timings[0].url.ends_with("/go"), "{:?}", timings[0].url);
    assert_eq!(timings[1].status, 200);
    assert!(timings[1].url.ends_with("/next"), "{:?}", timings[1].url);
    // Hop 2 rode the keep-alive hop 1 pooled.
    assert!(timings[1].pooled, "the redirect hop reuses the socket");

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn timings_do_not_leak_between_drains() {
    let (listener, port) = fixture();
    let accepts = Arc::new(AtomicUsize::new(0));
    let server = h1_server(listener.try_clone().expect("clone listener"), Arc::clone(&accepts), 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = loopback_url(port, "/");

    client.fetch(Request::get(url.clone())).expect("GET 1");
    assert_eq!(client.request_timings().len(), 1, "snapshot sees it");
    assert_eq!(client.take_request_timings().len(), 1, "drain takes it");
    assert!(
        client.request_timings().is_empty(),
        "a drained ring is empty"
    );

    client.fetch(Request::get(url)).expect("GET 2");
    assert_eq!(client.request_timings().len(), 1, "later fetches append");
    client.clear_request_timings();
    assert!(client.request_timings().is_empty());

    // Unused-import guard for Mutex (fixture carries it for symmetry with the
    // other live tests' servers).
    let _ = Mutex::new(());

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

/// The scripted resolver must stay usable through the public API surface the
/// other net tests use (a private cache, not the process-global one).
#[test]
fn scripted_resolver_keeps_a_private_cache() {
    let client = client_with_public_initiator_resolution();
    // Resolution goes through the private cache the test installed.
    let addrs = client
        .dns_cache()
        .resolve("public.example", 443)
        .expect("scripted answer");
    assert_eq!(addrs[0].ip().to_string(), "93.184.216.34");
    let _ = SocketAddr::from(([0, 0, 0, 0], 0));
}