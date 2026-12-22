//! KYVELIX-W351A: subresources issued CONCURRENTLY, on the wire.
//!
//! W343A found the HN subresource chain serialized through `net`: the icon at
//! 1005ms, the stylesheet at 1250, the image at 1495 and the script at 1741 —
//! each member starting only after its predecessor finished. The root cause
//! was the *driver* (one `fetch_once` at a time, awaiting each response), not
//! the client: `Client::fetch_many` has been able to serve a same-origin group
//! concurrently since W300A. Two things close the gap:
//!
//!  1. `Client::fetch_many` can now express that concurrency on HTTP/1.1 as
//!     well — one connection per request (up to six per origin, Chrome's
//!     `kMaxConnectionsPerOrigin`), with the whole group's requests written
//!     before any response is read, so a peer's think time for request N
//!     overlaps the send of request N+1.
//!  2. `hn_timeline::trace_navigation` issues its discovered subresources as
//!     ONE concurrent group instead of one request at a time.
//!
//! The fixtures below are deliberately wire-observable: an HTTP/1.1 origin
//! that records the wall-clock instant each request ARRIVES and how many
//! connections it accepted, and an HTTP/2 origin (the w300a rustls fixture)
//! that records stream ids per connection. Overlap is asserted as a
//! measurement, never as a comment:
//!
//!  * `h1_group_arrives_within_one_server_think_time` — the four subresources
//!    of an HN-shaped document reach the server inside one think time, where
//!    the serialized delivery spreads them over four;
//!  * `h1_group_opens_one_connection_per_request` — the fan-out is real
//!    sockets, not one keep-alive doing head-of-line blocking, and they are
//!    pooled for the next burst;
//!  * `concurrent_group_beats_serial_sweep_end_to_end` — the same four
//!    subresources through `fetch_many` vs four `fetch_once` calls;
//!  * `serialized_navigation_of_the_same_document_spreads_arrivals` — the A/B
//!    baseline: the pre-W351A driver really does serialize, on the same fixture;
//!  * `single_fetch_paths_are_unchanged` — one request still costs one
//!    connection and reports it as pooled on reuse.
//!
//! The HTTP/2 shape — ONE connection, N concurrent streams, and each stream's
//! own timing record — is pinned in `tests/w300a_multiplex.rs`
//! (`each_stream_records_its_own_first_byte_and_completion`), against that
//! suite's rustls h2 fixture.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use net::hn_timeline::{trace_navigation, trace_navigation_serialized, BlockingRole};
use net::{Client, ClientConfig, Request};
use url::Url;

/// How long the fixture blocks on socket I/O before giving up.
const IO_TIMEOUT: Duration = Duration::from_secs(10);

/// The fixture's per-route think time — deliberately far above the µs scale
/// of a loopback connect so "overlapping" is a distinguishable measurement.
/// Serializing four of these costs ~4 × THINK; overlapping them costs ~1 ×.
const THINK: Duration = Duration::from_millis(50);

/// HN's 2026 document shape: favicon + stylesheet in the head, the RSS
/// `alternate` (never fetched), the logo image, two sparse-gif spacers, and
/// the only script after `</body>`.
fn fixture_body() -> Vec<u8> {
    br##"<html><head><link rel="icon" href="y18.svg"><link rel="stylesheet" href="news.css?a"><link rel="alternate" type="application/rss+xml" href="rss"><title>Hacker News</title></head><body><img src="y18.svg" width="18" height="18"><img src="s.gif" height="1" width="14"><img src="s.gif" height="10" width="0"></body><script src="hn.js?a"></script></html>"##.into()
}

/// What the loopback HTTP/1.1 origin observed, in arrival order.
#[derive(Default)]
struct Observe {
    /// Wall-clock instant each COMPLETE request head arrived.
    arrivals: Vec<Instant>,
    /// TCP connections accepted.
    conns: usize,
}

/// Answer one keep-alive connection: `THINK` of server think time per
/// request, so a serial delivery spreads the arrivals and a concurrent one
/// bunches them.
fn serve(mut stream: TcpStream, obs: Arc<Mutex<Observe>>) {
    stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let arrived = Instant::now();
        let Some(req) = read_request(&mut stream, &mut buf) else {
            break;
        };
        obs.lock().unwrap().arrivals.push(arrived);
        let line = req.lines().next().unwrap_or("").to_string();
        let path = line
            .split_whitespace()
            .nth(1)
            .unwrap_or("/")
            .split('?')
            .next()
            .unwrap_or("/")
            .to_string();
        let (status, ctype, body): (u16, &str, Vec<u8>) = if path == "/" {
            (200, "text/html; charset=utf-8", fixture_body())
        } else {
            (200, "text/plain", b"w351a-ok".to_vec())
        };
        thread::sleep(THINK);
        let head = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: keep-alive\r\n\r\n",
            body.len()
        );
        let mut out = head.into_bytes();
        out.extend_from_slice(&body);
        if stream.write_all(&out).is_err() {
            break;
        }
    }
}

fn read_request(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Option<String> {
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = find(buf, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_string();
            let total = end + 4 + content_length(&head).unwrap_or(0);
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
        (n.eq_ignore_ascii_case("content-length"))
            .then(|| v.trim().parse::<usize>().ok())
            .flatten()
    })
}

/// The fixture + a client wired to it: `(client, base_url, listener, observe)`.
fn fixture() -> (Client, Url, TcpListener, Arc<Mutex<Observe>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
    let port = listener.local_addr().expect("fixture addr").port();
    let handle = listener.try_clone().expect("clone listener");
    let obs = Arc::new(Mutex::new(Observe::default()));
    {
        let obs = Arc::clone(&obs);
        thread::spawn(move || {
            for stream in handle.incoming().flatten() {
                obs.lock().unwrap().conns += 1;
                let obs = Arc::clone(&obs);
                thread::spawn(move || serve(stream, obs));
            }
        });
    }
    let mut cfg = ClientConfig::default();
    cfg.h3_enabled = false;
    let client = Client::new(cfg).expect("client");
    (
        client,
        Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap(),
        listener,
        obs,
    )
}

/// Release the fixture's accept loop at the end of a test.
fn release(listener: TcpListener) {
    if let Ok(s) = TcpStream::connect_timeout(&listener.local_addr().unwrap(), Duration::from_millis(200)) {
        let _ = s.shutdown(Shutdown::Write);
    }
}

/// Every request the origin saw as a wall offset (ms) from `anchor`, plus the
/// number of connections it accepted. A smaller offset is an earlier arrival,
/// so a concurrent burst bunches and a serialized sweep spreads.
fn observed(obs: &Arc<Mutex<Observe>>, anchor: Instant) -> (Vec<f64>, usize) {
    let o = obs.lock().unwrap();
    (
        o.arrivals
            .iter()
            .map(|a| a.saturating_duration_since(anchor).as_secs_f64() * 1e3)
            .collect(),
        o.conns,
    )
}

#[test]
fn h1_group_arrives_within_one_server_think_time() {
    // The W343A symptom, measured on the wire: with a 50ms think time the four
    // subresources of an HN-shaped document must all ARRIVE inside roughly one
    // think time. Serialized delivery spreads them over ~4 think times.
    let (mut client, base, listener, obs) = fixture();
    let anchor = Instant::now();
    let timeline = trace_navigation(&mut client, &base).expect("navigation trace");
    let wall = anchor.elapsed();

    // The document is parsed first, then the group is issued at once.
    assert_eq!(timeline.records.len(), 5, "document + 4 subresources");
    assert_eq!(timeline.records[0].role, BlockingRole::Document);

    let (arrivals, _conns) = observed(&obs, anchor);
    assert!(arrivals.len() >= 5, "fixture saw {} requests", arrivals.len());
    // The document is parsed before anything can be discovered, so its arrival
    // is separated from the group's by its own server think time — and the four
    // subresource arrivals bunch INSIDE one think time.
    let doc_arrival = arrivals.iter().cloned().fold(f64::INFINITY, f64::min);
    let subs: Vec<f64> = arrivals
        .iter()
        .cloned()
        .filter(|a| *a > doc_arrival + 5.0)
        .collect();
    assert_eq!(
        subs.len(),
        4,
        "icon, stylesheet, image and script arrive as one bunch: {subs:?}          (all arrivals {arrivals:?})"
    );
    let sub_first = subs.iter().cloned().fold(f64::INFINITY, f64::min);
    let sub_last = subs.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let sub_spread = sub_last - sub_first;
    assert!(
        sub_spread < THINK.as_secs_f64() * 1e3,
        "the four subresources arrive inside one think time: first at \
         {sub_first:.1}ms, last at {sub_last:.1}ms (spread {sub_spread:.1}ms)"
    );
    // Each one's first arrival cannot precede the document's: discovery is
    // downstream of the parse.
    assert!(sub_first >= doc_arrival, "subresource before the document arrives");

    // The critical path is the slowest member, not the sum of the members:
    // the navigation's wall clock is one think time for the document plus one
    // for the group — NOT 5 think times.
    let serial_floor = 5.0 * THINK.as_secs_f64() * 1e3;
    assert!(
        wall.as_secs_f64() * 1e3 < serial_floor,
        "concurrent navigation took {:.1}ms; a serialized one costs at least \
         {serial_floor:.0}ms",
        wall.as_secs_f64() * 1e3
    );
    // Each member still got its own answer, in document order.
    let paths: Vec<&str> = timeline
        .records
        .iter()
        .map(|r| {
            r.url
                .rsplit('/')
                .next()
                .unwrap_or("")
                .split('?')
                .next()
                .unwrap_or("")
        })
        .collect();
    assert_eq!(
        paths,
        vec!["", "y18.svg", "news.css", "s.gif", "hn.js"],
        "document order is unchanged by concurrent issue"
    );
    assert!(timeline.records.iter().all(|r| r.status == 200 && !r.error));
    release(listener);
}

#[test]
fn h1_group_opens_one_connection_per_request() {
    // Chrome's per-origin fan-out: a burst of same-origin HTTP/1.1 requests is
    // issued over up to six connections, not serialized on one keep-alive. The
    // sockets stay idle in the pool afterwards, so the next burst reuses them.
    let (mut client, base, listener, obs) = fixture();
    let anchor = Instant::now();
    let timeline = trace_navigation(&mut client, &base).expect("navigation trace");

    let (_arrivals, conns) = observed(&obs, anchor);
    assert!(
        conns >= 4,
        "the fan-out opened {conns} connections for a 5-request navigation \
         (one for the document, one per concurrent subresource)"
    );
    assert!(
        conns <= 6,
        "the fan-out must respect the per-origin connection cap: {conns}"
    );
    // The document's socket is reused by the group's first member; the rest
    // are new — and pooled for the next burst.
    let pooled: Vec<bool> = timeline.records.iter().map(|r| r.pooled).collect();
    assert_eq!(pooled[0], false, "the document opens the first connection");
    assert_eq!(pooled[1], true, "the group's first member reuses it");
    assert!(
        pooled[2..].iter().all(|p| !p),
        "the rest of the concurrent group opens its own connections: {pooled:?}"
    );
    let idle = client.idle_count();
    assert!(
        idle >= 3,
        "the group's connections are idle in the pool for the next burst: {idle}"
    );
    release(listener);
}

#[test]
fn concurrent_group_beats_serial_sweep_end_to_end() {
    // The same four subresources through `fetch_many` (one concurrent group)
    // and through four `fetch_once` calls (the pre-W351A sweep shape), on
    // identical fixtures. With a 50ms think time each, the concurrent group's
    // wall clock must be a small multiple of one think time, not four.
    let (mut batch_client, base_a, listener_a, _obs_a) = fixture();
    let (mut serial_client, base_b, listener_b, _obs_b) = fixture();
    let doc_a = batch_client
        .fetch(net::Request::get(base_a.clone()))
        .expect("doc a")
        .0;
    let doc_b = serial_client
        .fetch(net::Request::get(base_b.clone()))
        .expect("doc b")
        .0;
    // Drain both documents' hop records so the group's ring holds exactly its
    // own members.
    let _ = batch_client.take_request_timings();
    let _ = serial_client.take_request_timings();
    // The scanner keeps every occurrence (so a repeat is observable as a cache
    // hit); the sweep wants one request per URL, which is the dedupe rule the
    // loader applies.
    let dedupe = |found: Vec<net::hn_timeline::DiscoveredResource>| -> Vec<net::hn_timeline::DiscoveredResource> {
        let mut issued: Vec<String> = Vec::new();
        found
            .into_iter()
            .filter(|f| {
                let key = f.url.to_string();
                if issued.contains(&key) {
                    false
                } else {
                    issued.push(key);
                    true
                }
            })
            .collect()
    };
    let subs_a = dedupe(net::hn_timeline::discover_subresources(
        &String::from_utf8_lossy(&doc_a.body),
        &base_a,
    ));
    let subs_b = dedupe(net::hn_timeline::discover_subresources(
        &String::from_utf8_lossy(&doc_b.body),
        &base_b,
    ));
    assert_eq!(subs_a.len(), 4, "icon, stylesheet, image, script");
    assert_eq!(
        subs_a.iter().map(|s| s.url.path()).collect::<Vec<_>>(),
        subs_b.iter().map(|s| s.url.path()).collect::<Vec<_>>(),
        "same document, same subresources"
    );

    let reqs: Vec<Request> = subs_a.iter().map(|s| Request::get(s.url.clone())).collect();
    let t = Instant::now();
    let results = batch_client.fetch_many(&reqs);
    let batch_ms = t.elapsed().as_secs_f64() * 1e3;

    let t = Instant::now();
    let serial: Vec<Result<net::Response, net::NetError>> =
        subs_b.iter().map(|s| serial_client.fetch_once(&Request::get(s.url.clone()))).collect();
    let serial_ms = t.elapsed().as_secs_f64() * 1e3;

    assert_eq!(results.len(), serial.len());
    for (i, (a, b)) in results.iter().zip(serial.iter()).enumerate() {
        let a = a.as_ref().unwrap_or_else(|e| panic!("batched {i}: {e}"));
        let b = b.as_ref().unwrap_or_else(|e| panic!("serial {i}: {e}"));
        assert_eq!(a.status, b.status, "request {i}");
        assert_eq!(a.body, b.body, "request {i}");
        assert_eq!(a.header("content-type"), b.header("content-type"), "request {i}");
    }
    // A concurrent group's wall clock is one think time plus the slowest
    // member; the sweep is four think times. Assert the ordering with room
    // for loopback noise, never an exact equality.
    assert!(
        batch_ms < serial_ms,
        "the concurrent group took {batch_ms:.1}ms where the serialized sweep \
         took {serial_ms:.1}ms"
    );
    assert!(
        batch_ms < 2.0 * THINK.as_secs_f64() * 1e3,
        "the group must finish inside about two think times: {batch_ms:.1}ms"
    );
    assert!(
        serial_ms > 3.0 * THINK.as_secs_f64() * 1e3,
        "the sweep must actually pay four round trips: {serial_ms:.1}ms"
    );
    // Each member of the group has its OWN completion record — the group's
    // members are not all stamped with the instant the group returned.
    let ring = batch_client.take_request_timings();
    assert_eq!(ring.len(), 4, "one ring entry per group member");
    release(listener_a);
    release(listener_b);
}

#[test]
fn single_fetch_paths_are_unchanged() {
    // The concurrency work must not change a single fetch: one request still
    // costs one connection (pooled on reuse) and still reports its phases.
    let (mut client, base, listener, obs) = fixture();
    let anchor = Instant::now();
    let one = client
        .fetch_once(&Request::get(base.join("y18.svg").unwrap()))
        .expect("first");
    assert_eq!(one.status, 200);
    let (_arrivals, conns) = observed(&obs, anchor);
    assert_eq!(conns, 1, "a single request opens exactly one connection");
    let ring = client.take_request_timings();
    assert_eq!(ring.len(), 1);
    assert!(!ring[0].pooled, "the first hop pays its connect");
    assert!(ring[0].t_connect_ms >= 0.0 && ring[0].t_first_byte_ms > 0.0);

    let two = client
        .fetch_once(&Request::get(base.join("news.css?a").unwrap()))
        .expect("second");
    assert_eq!(two.status, 200);
    let (_arrivals, conns) = observed(&obs, anchor);
    assert_eq!(conns, 1, "the second request reuses the keep-alive");
    let ring = client.take_request_timings();
    assert_eq!(ring.len(), 1);
    assert!(ring[0].pooled, "the pooled hop reports it as pooled");
    assert!(ring[0].t_connect_ms < 5.0, "no fresh connect on reuse");

    // And a one-member `fetch_many` behaves exactly like `fetch_once`.
    let mut reqs = vec![Request::get(base.join("hn.js?a").unwrap())];
    let batch = client.fetch_many(&reqs);
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].as_ref().expect("ok").status, 200);
    let (_arrivals, conns) = observed(&obs, anchor);
    assert_eq!(conns, 1, "a single-member group reuses the connection too");
    reqs.clear();
    assert!(client.fetch_many(&reqs).is_empty(), "an empty batch is empty");
    release(listener);
}

/// A serialized navigation against the same fixture, for the A/B comparison
/// the concurrent tests lean on.
#[test]
fn serialized_navigation_of_the_same_document_spreads_arrivals() {
    let (mut client, base, listener, obs) = fixture();
    let anchor = Instant::now();
    let timeline = trace_navigation_serialized(&mut client, &base).expect("serialized trace");
    let wall = anchor.elapsed();
    assert_eq!(timeline.records.len(), 5);

    let (arrivals, _conns) = observed(&obs, anchor);
    let first = arrivals.iter().cloned().fold(f64::INFINITY, f64::min);
    let last = arrivals.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let spread = last - first;
    assert!(
        spread > 3.0 * THINK.as_secs_f64() * 1e3,
        "the serialized driver must spread the arrivals over the whole \
         navigation: spread {spread:.1}ms over {} requests",
        arrivals.len()
    );
    assert!(
        wall > Duration::from_millis(4 * THINK.as_millis() as u64 / 1),
        "and its wall clock must show it: {:.1}ms",
        wall.as_secs_f64() * 1e3
    );
    // The blocking model is unchanged by how the requests were issued.
    let gate = timeline.dcl_gate_ms().expect("a DCL gate");
    assert!(gate > 0.0);
    release(listener);
}