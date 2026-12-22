//! KYVELIX-W252A: network partition keys in the connection pool.
//!
//! Fetch's [network partition key] decides whether two requests may share a
//! connection: a socket opened under one key is never handed to a request
//! carrying another, even when both target the same origin. Chrome implements
//! it as the `NetworkIsolationKey`'s top-frame site and partitions its socket
//! pool by it, so a subresource fetched by a page on `a.example` never rides a
//! connection a page on `b.example` opened to the same CDN — reusing across
//! that boundary is a cross-site tracking leak.
//!
//! Every test drives the REAL `net::Client` fetch path against a loopback
//! fixture server that counts accepted TCP connections, so "did the client
//! reuse the socket?" is answered by the server's accept counter — the same
//! method `pool_reuse.rs` uses for the origin half of the pool key.
//!
//! Coverage:
//!  1. `same_top_frame_site_reuses_one_connection` — 5 sequential GETs under
//!     one top-frame site → ONE accept (the partition must not fragment the
//!     pool within a frame tree).
//!  2. `different_top_frame_sites_open_separate_connections` — two sites
//!     interleave requests to the SAME origin → TWO accepts, and returning to
//!     the first site reuses ITS socket (no third).
//!  3. `initiator_site_is_the_default_partition` — no explicit top-frame site:
//!     two different initiator sites partition, and one initiator's requests
//!     reuse its own socket.
//!  4. `same_site_subdomains_share_one_connection` — `a.example` and
//!     `www.a.example` are one site (eTLD+1), so they share.
//!  5. `redirect_carries_the_partition` — a redirect hop keeps the original
//!     top-frame site, so the chain's sockets stay in one partition.
//!
//! [network partition key]: https://fetch.spec.whatwg.org/#network-partition-key

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use net::fetch_metadata::{FetchDest, FetchMetadata, FetchMode, Origin};
use net::{Client, ClientConfig, Request};
use url::Url;

/// How long the fixture server blocks on a read before giving up (so a server
/// thread can never outlive its test).
const IO_TIMEOUT: Duration = Duration::from_secs(3);

// ---------------------------------------------------------------------------
// HTTP/1.1 fixture server (keep-alive, counts accepts)
// ---------------------------------------------------------------------------

/// Serve up to `max_accepts` TCP connections, counting every accept.
///
/// The bound is `expected_real_accepts + 1`: the test connects one final
/// "wakeup" socket after its assertions so the accept loop can end and the
/// thread stays joinable (the wakeup accept happens after the assertions, so
/// it never disturbs the counted value).
///
/// Each connection is served on its own thread, because a partitioned pool
/// holds SEVERAL sockets to one origin open at once and the accept loop must
/// not block behind the first one's keep-alive read.
fn h1_server(
    listener: TcpListener,
    accepts: Arc<AtomicUsize>,
    max_accepts: usize,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut conn_index = 0usize;
        for _ in 0..max_accepts {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            accepts.fetch_add(1, Ordering::SeqCst);
            conn_index += 1;
            thread::spawn(move || serve_h1_conn(stream, conn_index));
        }
    })
}

/// Answer every request on one keep-alive connection with `resp-<n>-<k>`.
fn serve_h1_conn(mut stream: TcpStream, conn_index: usize) {
    stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
    let mut buf: Vec<u8> = Vec::new();
    let mut served = 0usize;
    loop {
        if read_request(&mut stream, &mut buf).is_none() {
            break;
        }
        served += 1;
        let body = format!("resp-{conn_index}-{served}");
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
        if stream.write_all(head.as_bytes()).is_err() || stream.write_all(body.as_bytes()).is_err()
        {
            break;
        }
    }
}

/// Read one complete request (head + declared body) off `stream`.
/// `buf` carries over-read bytes between calls (keep-alive pipelining safety).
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

/// Wake the bounded accept loop so its thread can exit and be joined. The
/// listener was cloned into the server thread; connecting on the kept handle
/// still lands on the same socket. The half-close makes the server's next
/// read return EOF at once, so no test waits out the read timeout.
fn wakeup(listener: &TcpListener) {
    if let Ok(addr) = listener.local_addr() {
        if let Ok(s) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) {
            let _ = s.shutdown(Shutdown::Write);
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// A request to `url` carrying an explicit top-frame site.
fn req_with_site(url: &Url, site: &str) -> Request {
    Request::get(url.clone()).with_top_frame_site(site.to_string())
}

/// A request to `url` whose Fetch Metadata initiator is `initiator` (and which
/// carries no explicit top-frame site, so the initiator IS the partition).
fn req_with_initiator(url: &Url, initiator: &str) -> Request {
    let origin = Origin::from_url(&Url::parse(initiator).expect("initiator parses"))
        .expect("initiator origin");
    Request::get(url.clone()).with_fetch_metadata(
        FetchMetadata::new(url.clone(), FetchDest::Empty, FetchMode::NoCors)
            .with_initiator(Some(origin)),
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn same_top_frame_site_reuses_one_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    // 1 real accept + 1 wakeup.
    let server = h1_server(
        listener.try_clone().expect("clone listener"),
        Arc::clone(&accepts),
        2,
    );

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
    for i in 0..5 {
        let resp = client
            .fetch_once(&req_with_site(&url, "https://a.example"))
            .expect("GET succeeds");
        assert_eq!(resp.status, 200);
        // Body proves the SAME connection served every request in order.
        assert_eq!(resp.body, format!("resp-1-{}", i + 1).into_bytes());
    }
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "5 sequential requests in ONE frame tree must reuse ONE keep-alive socket"
    );
    assert_eq!(
        client.idle_count(),
        1,
        "the socket sits idle in the pool afterwards"
    );

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn different_top_frame_sites_open_separate_connections() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    // 2 real accepts (one per partition) + 1 wakeup.
    let server = h1_server(
        listener.try_clone().expect("clone listener"),
        Arc::clone(&accepts),
        3,
    );

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();

    // a.example opens the first socket.
    let r1 = client
        .fetch_once(&req_with_site(&url, "https://a.example"))
        .expect("a.example GET");
    assert_eq!(r1.body, b"resp-1-1");
    // b.example must NOT ride it — same origin, different top frame.
    let r2 = client
        .fetch_once(&req_with_site(&url, "https://b.example"))
        .expect("b.example GET");
    assert_eq!(r2.body, b"resp-2-1");
    // Returning to a.example reuses ITS socket, not b.example's.
    let r3 = client
        .fetch_once(&req_with_site(&url, "https://a.example"))
        .expect("a.example GET again");
    assert_eq!(r3.body, b"resp-1-2");

    assert_eq!(
        accepts.load(Ordering::SeqCst),
        2,
        "two top-frame sites to one origin must open TWO connections (Chrome's NetworkIsolationKey)"
    );
    assert_eq!(
        client.idle_count(),
        2,
        "both partitions keep their socket idle"
    );

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn initiator_site_is_the_default_partition() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    // 2 real accepts (one per initiator site) + 1 wakeup.
    let server = h1_server(
        listener.try_clone().expect("clone listener"),
        Arc::clone(&accepts),
        3,
    );

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();

    // No explicit top-frame site: the initiator's site is the partition.
    let r1 = client
        .fetch_once(&req_with_initiator(&url, "https://a.example/"))
        .expect("a.example initiator GET");
    assert_eq!(r1.body, b"resp-1-1");
    let r2 = client
        .fetch_once(&req_with_initiator(&url, "https://b.example/"))
        .expect("b.example initiator GET");
    assert_eq!(r2.body, b"resp-2-1");
    // Same initiator again — its socket is still pooled.
    let r3 = client
        .fetch_once(&req_with_initiator(&url, "https://a.example/"))
        .expect("a.example initiator GET again");
    assert_eq!(r3.body, b"resp-1-2");

    assert_eq!(
        accepts.load(Ordering::SeqCst),
        2,
        "two initiator sites must open two connections, and a repeat reuses the first"
    );

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn same_site_subdomains_share_one_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    // 1 real accept + 1 wakeup.
    let server = h1_server(
        listener.try_clone().expect("clone listener"),
        Arc::clone(&accepts),
        2,
    );

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();

    // `a.example` and `www.a.example` are one site (eTLD+1), so a subresource
    // fetched by the subdomain rides the top-level site's socket.
    let r1 = client
        .fetch_once(&req_with_initiator(&url, "https://a.example/"))
        .expect("a.example GET");
    assert_eq!(r1.body, b"resp-1-1");
    let r2 = client
        .fetch_once(&req_with_initiator(&url, "https://www.a.example/"))
        .expect("www.a.example GET");
    assert_eq!(r2.body, b"resp-1-2");

    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "subdomains of one registrable domain are ONE partition"
    );

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn redirect_carries_the_partition() {
    // The redirect hop is a fresh request built by `redirect_request`; the
    // partition belongs to the frame that started the request, so it must
    // survive the hop unchanged.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    // 1 real accept + 1 wakeup.
    let server = h1_server(
        listener.try_clone().expect("clone listener"),
        Arc::clone(&accepts),
        2,
    );

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/start")).unwrap();
    let req = req_with_site(&url, "https://a.example");

    // A 302 to another path on the same origin: the redirect request keeps
    // the top-frame site, so the second hop reuses the first hop's socket.
    let resp = net::h1::Response {
        status: 302,
        reason: "Found".into(),
        http_minor: 1,
        headers: {
            let mut h = net::Headers::new();
            h.append("Location", "/next");
            h
        },
        body: Vec::new(),
        keep_alive: true,
    };
    let next = net::client::redirect_request(&req, &resp).expect("redirect request builds");
    assert_eq!(
        next.top_frame_site.as_deref(),
        Some("https://a.example"),
        "the partition carries across the redirect hop"
    );
    // And the pool key it produces is the one the original request pooled
    // under — no second socket for the redirected hop.
    let r = client.fetch_once(&next).expect("redirected GET");
    assert_eq!(r.status, 200);
    assert_eq!(accepts.load(Ordering::SeqCst), 1);

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}
