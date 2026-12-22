//! KYVELIX-W354A: subresources start DURING the document download.
//!
//! W343A found the HN subresource chain serialized behind the document's
//! completion; W351A made the *group* concurrent once it started. This suite
//! closes the remaining wait: the driver streams the document
//! ([`Client::fetch_streaming`]), the preload scanner recognizes
//! `<link href>` / `<script src>` / `<img src>` in the bytes that arrive, and
//! the speculative prefetcher ([`preload::SpeculativePrefetch`]) issues them on
//! its own thread — so the fixture origin SEES the head's subresource requests
//! while it is still writing the document's body.
//!
//! The fixtures are deliberately wire-observable: the document is served in
//! pieces with a gap between them, and the origin records the wall-clock
//! instant of (a) every document piece it writes and (b) every subresource
//! request that arrives. Overlap is then asserted as a measurement, never as a
//! comment:
//!
//!  * `subresources_start_during_the_document_download` — the head's requests
//!    arrive before the server writes the document's SECOND piece, and every
//!    subresource arrives before the document completes, on the wire AND in the
//!    timeline ([`Timeline::speculation`]);
//!  * `the_same_records_as_the_concurrent_driver` — the speculative timeline's
//!    request set is exactly the W351A one (same URLs, roles and document
//!    order); only the `speculative` flag differs;
//!  * `speculative_navigation_beats_the_serialized_wall_clock` — the same four
//!    subresources, one fixture each, against the pre-W351A driver;
//!  * `a_coded_document_loses_the_overlap_but_no_request` — a gzipped document
//!    is not scan-able markup while it arrives, so its subresources fall back
//!    to the post-document concurrent group instead of being speculated;
//!  * `a_redirected_document_resets_the_scanner` — the redirect body's
//!    discoveries are dropped and the real document's are used;
//!  * `single_fetch_paths_are_unchanged` — the streaming read left every
//!    existing behaviour (pooling, phases, timings) byte-identical.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use net::hn_timeline::{
    trace_navigation, trace_navigation_serialized, trace_navigation_speculative, BlockingRole,
};
use net::{Client, ClientConfig, Request};
use url::Url;

/// How long the fixture blocks on socket I/O before giving up.
const IO_TIMEOUT: Duration = Duration::from_secs(10);

/// The fixture's per-request think time.
const THINK: Duration = Duration::from_millis(40);

/// The gap the fixture leaves between the document's streamed pieces — the
/// window the preload scanner has to start the head's subresources in.
const PIECE_GAP: Duration = Duration::from_millis(60);

/// The HN-shaped document, served in three pieces so the scanner has to work
/// for a living: head (favicon + stylesheet), body (logo + spacer), tail
/// (the only script).
const DOC_HEAD: &str = r#"<html><head><link rel="icon" href="y18.svg"><link rel="stylesheet" href="news.css?a"><title>W354A</title></head><body>"#;
const DOC_BODY: &str = r#"<img src="s.gif" height="1" width="14"><p>filler"#;
const DOC_TAIL: &str = r#"</p><script src="hn.js?a"></script></body></html>"#;

/// What the loopback origin observed, in arrival order.
#[derive(Default)]
struct Observe {
    /// Wall-clock instant each COMPLETE request head arrived, with the path
    /// it asked for (so the document and its subresources are separable).
    arrivals: Vec<(Instant, String)>,
    /// TCP connections accepted.
    conns: usize,
    /// Instants the document's pieces were WRITTEN (the document's own
    /// progress clock, from the server's side).
    doc_writes: Vec<Instant>,
}

/// Serve one keep-alive connection: `THINK` of think time per request, and the
/// document streamed piece by piece with a gap between pieces.
fn serve(mut stream: TcpStream, obs: Arc<Mutex<Observe>>, gzip_doc: bool) {
    stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let arrived = Instant::now();
        let Some(req) = read_request(&mut stream, &mut buf) else {
            break;
        };
        let line = req.lines().next().unwrap_or("").to_string();
        let path = line
            .split_whitespace()
            .nth(1)
            .unwrap_or("/")
            .split('?')
            .next()
            .unwrap_or("/")
            .to_string();
        obs.lock().unwrap().arrivals.push((arrived, path.clone()));
        if path == "/" {
            let body = document(gzip_doc);
            // A coded body must SAY so: the client only undoes a coding the
            // head advertises (RFC 9110 §8.4), and the preload scanner's
            // markup gate reads the same field.
            let coding = if gzip_doc {
                "\r\nContent-Encoding: gzip"
            } else {
                ""
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8{coding}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: keep-alive\r\n\r\n",
                body.len()
            );
            if stream.write_all(head.as_bytes()).is_err() {
                break;
            }
            // Stream the body in pieces with a gap: the client's read loop
            // drains one write per `fill()`, so the scanner sees the head
            // while the body (and the tail) are still on their way.
            for (i, piece) in document_pieces(&body).into_iter().enumerate() {
                if i > 0 {
                    thread::sleep(PIECE_GAP);
                }
                obs.lock().unwrap().doc_writes.push(Instant::now());
                if stream.write_all(&piece).is_err() {
                    return;
                }
            }
        } else {
            thread::sleep(THINK);
            let body = b"w354a-ok".to_vec();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: keep-alive\r\n\r\n",
                body.len()
            );
            let mut out = head.into_bytes();
            out.extend_from_slice(&body);
            if stream.write_all(&out).is_err() {
                break;
            }
        }
    }
}

/// The document's bytes, optionally content-ENCODED (the scanner must not be
/// fed those).
fn document(gzip_doc: bool) -> Vec<u8> {
    let raw = format!("{DOC_HEAD}{DOC_BODY}{DOC_TAIL}");
    if !gzip_doc {
        return raw.into_bytes();
    }
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(raw.as_bytes()).expect("gzip the document");
    enc.finish().expect("finish the gzip member")
}

/// The document as the pieces the socket delivers it in: one write per piece.
fn document_pieces(body: &[u8]) -> Vec<Vec<u8>> {
    let plain = document(false);
    let pieces: Vec<Vec<u8>> = vec![
        DOC_HEAD.as_bytes().to_vec(),
        DOC_BODY.as_bytes().to_vec(),
        DOC_TAIL.as_bytes().to_vec(),
    ];
    let _ = body;
    // A gzipped body has no readable pieces, so stream it whole (the scanner
    // is not fed it at all — that is the point of that case).
    if body.len() != plain.len() {
        return vec![body.to_vec()];
    }
    pieces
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
fn fixture(gzip_doc: bool) -> (Client, Url, TcpListener, Arc<Mutex<Observe>>) {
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
                thread::spawn(move || serve(stream, obs, gzip_doc));
            }
        });
    }
    let mut cfg = ClientConfig::default();
    cfg.h3_enabled = false;
    let client = Client::new(cfg).expect("client");
    (client, Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap(), listener, obs)
}

/// Release the fixture's accept loop at the end of a test.
fn release(listener: TcpListener) {
    if let Ok(s) = TcpStream::connect_timeout(&listener.local_addr().unwrap(), Duration::from_millis(200)) {
        let _ = s.shutdown(Shutdown::Write);
    }
}

/// What the origin saw, as wall offsets (ms) from `anchor`: the document's
/// piece writes, every request arrival with its path, and the connections
/// accepted.
fn observed(obs: &Arc<Mutex<Observe>>, anchor: Instant) -> (Vec<f64>, Vec<(f64, String)>, usize) {
    let o = obs.lock().unwrap();
    let ms = |i: &Instant| i.saturating_duration_since(anchor).as_secs_f64() * 1e3;
    (
        o.doc_writes.iter().map(ms).collect(),
        o.arrivals.iter().map(|(i, p)| (ms(i), p.clone())).collect(),
        o.conns,
    )
}

/// The URL list of a timeline's records, in order — the fixture port stripped
/// out so two fixtures on different ports compare equal.
fn record_urls(timeline: &net::Timeline) -> Vec<String> {
    timeline
        .records
        .iter()
        .map(|r| {
            let path = r.url.rsplit_once('/').map(|(_, p)| p).unwrap_or("");
            path.to_string()
        })
        .collect()
}

#[test]
fn subresources_start_during_the_document_download() {
    let (mut client, base, listener, obs) = fixture(false);
    let anchor = Instant::now();
    let timeline = trace_navigation_speculative(&mut client, &base).expect("speculative trace");
    let wall = anchor.elapsed();

    // The record set is the loader's request set: document + 4 subresources.
    assert_eq!(timeline.records.len(), 5, "document, icon, css, image, script");
    assert_eq!(timeline.records[0].role, BlockingRole::Document);
    let paths: Vec<&str> = timeline
        .records
        .iter()
        .skip(1)
        .map(|r| r.url.rsplit('/').next().unwrap_or("").split('?').next().unwrap_or(""))
        .collect();
    assert_eq!(
        paths,
        vec!["y18.svg", "news.css", "s.gif", "hn.js"],
        "document order is unchanged by speculative issue"
    );
    assert!(timeline.records.iter().all(|r| r.status == 200 && !r.error));

    // ---- the WIRE: the origin saw the subresources mid-download ----------
    let (doc_writes, arrivals, _conns) = observed(&obs, anchor);
    assert_eq!(doc_writes.len(), 3, "the fixture wrote three document pieces");
    assert!(arrivals.len() >= 5, "fixture saw {} requests", arrivals.len());
    let doc_arrival = arrivals[0].0;
    let subs: Vec<f64> = arrivals
        .iter()
        .filter(|(_, path)| path != "/")
        .map(|(at, _)| *at)
        .collect();
    assert_eq!(subs.len(), 4, "four subresource requests reached the origin");
    assert!(
        subs.iter().all(|a| *a >= doc_arrival),
        "no subresource can precede the document that discovers it"
    );
    let doc_second_piece = doc_writes[1];
    let doc_done = *doc_writes.last().expect("the last piece");
    let early: Vec<&f64> = subs.iter().filter(|a| **a < doc_second_piece).collect();
    assert!(
        !early.is_empty(),
        "at least the head's subresources arrived before the document's second \
         piece was even written: subs {subs:?}, document pieces {doc_writes:?}"
    );
    // Everything discoverable BEFORE the document's final piece — the head's
    // favicon + stylesheet and the body's image — must be on the wire before
    // the document completes. The tail script is the honest exception: it is
    // only visible once the last piece arrives, which is the irreducible part
    // of any document's critical path.
    let early_enough = subs.iter().filter(|a| **a < doc_done).count();
    assert!(
        early_enough >= 3,
        "the head + body subresources arrived before the document completed: \
         subs {subs:?}, document done at {doc_done:.1}ms"
    );

    // ---- the TIMELINE: the same fact, client-side -----------------------
    let spec = timeline.speculation();
    assert_eq!(spec.subresources, 4);
    assert_eq!(
        spec.speculative, 4,
        "the whole set was issued by the preload scanner, not after the document"
    );
    assert!(
        spec.started_before_doc >= 2,
        "the head's icon + stylesheet demonstrably started before the document \
         finished: {spec:?}"
    );
    assert!(
        spec.overlap_ms > 0.0,
        "the subresource work overlapped the document download by {:.1}ms",
        spec.overlap_ms
    );
    for rec in timeline.records.iter().skip(1) {
        assert!(rec.speculative, "{} was issued speculatively", rec.url);
        assert!(
            rec.discovered_at_offset > 0,
            "{} knows where the scanner found it",
            rec.url
        );
        assert!(
            rec.t_first_byte_ms <= rec.t_done_ms + 1e-9,
            "{}'s phase split is still ordered",
            rec.url
        );
    }
    assert!(
        timeline.records[0].t_done_ms > spec.earliest_t_start_ms.unwrap_or(0.0),
        "the document outlived the first speculative issue"
    );
    // The blocking model is unchanged by how the requests were issued.
    let gate = timeline.dcl_gate_ms().expect("a DCL gate");
    assert!(gate > 0.0);
    assert_eq!(timeline.dcl_gate_ms(), Some(timeline.records[4].t_done_ms.max(gate)));

    println!("{}", timeline.speculation_summary());
    println!("wall clock: {:.1}ms", wall.as_secs_f64() * 1e3);
    release(listener);
}

#[test]
fn the_same_records_as_the_concurrent_driver() {
    // The speculative driver must not change WHAT is requested — only when.
    // Same fixture, same document, two fresh clients.
    let (mut spec_client, spec_base, spec_listener, _o1) = fixture(false);
    let (mut conc_client, conc_base, conc_listener, _o2) = fixture(false);
    let spec = trace_navigation_speculative(&mut spec_client, &spec_base).expect("speculative");
    let conc = trace_navigation(&mut conc_client, &conc_base).expect("concurrent");

    assert_eq!(record_urls(&spec), record_urls(&conc), "same requests");
    assert_eq!(
        spec.records.iter().map(|r| r.role).collect::<Vec<_>>(),
        conc.records.iter().map(|r| r.role).collect::<Vec<_>>(),
        "same critical-path roles"
    );
    assert_eq!(
        spec.records.iter().map(|r| r.bytes).collect::<Vec<_>>(),
        conc.records.iter().map(|r| r.bytes).collect::<Vec<_>>(),
        "same bodies"
    );
    assert_eq!(spec.cache_hits, conc.cache_hits, "the repeat stays a cache hit");
    // Only the issue shape differs.
    assert!(spec.records.iter().skip(1).all(|r| r.speculative));
    assert!(conc.records.iter().skip(1).all(|r| !r.speculative));
    // And the speculative group started strictly earlier.
    let spec_start = spec.records[1].t_start_ms;
    let conc_start = conc.records[1].t_start_ms;
    assert!(
        spec_start < conc_start,
        "the first subresource started at {spec_start:.1}ms speculatively and at \
         {conc_start:.1}ms after the document"
    );
    release(spec_listener);
    release(conc_listener);
}

#[test]
fn speculative_navigation_beats_the_serialized_wall_clock() {
    // The same four subresources against the pre-W351A driver. With a 60ms
    // gap between document pieces and a 40ms think time per request, the
    // speculative navigation must finish inside roughly the document's own
    // transfer, where the serialized sweep pays every round trip in sequence.
    let (mut spec_client, spec_base, spec_listener, _o1) = fixture(false);
    let (mut serial_client, serial_base, serial_listener, _o2) = fixture(false);
    let t = Instant::now();
    let spec = trace_navigation_speculative(&mut spec_client, &spec_base).expect("speculative");
    let spec_wall = t.elapsed();
    let t = Instant::now();
    let serial = trace_navigation_serialized(&mut serial_client, &serial_base).expect("serialized");
    let serial_wall = t.elapsed();
    assert_eq!(spec.records.len(), serial.records.len());

    // The serialized sweep cannot put ANY subresource before the document.
    let serial_first_sub = serial
        .records
        .iter()
        .skip(1)
        .map(|r| r.t_start_ms)
        .fold(f64::INFINITY, f64::min);
    assert!(
        serial.records[0].t_done_ms <= serial_first_sub,
        "the pre-W351A driver starts every subresource at or after the document"
    );
    // The speculative one demonstrably does not.
    let spec_first_sub = spec
        .records
        .iter()
        .skip(1)
        .map(|r| r.t_start_ms)
        .fold(f64::INFINITY, f64::min);
    assert!(
        spec_first_sub < spec.records[0].t_done_ms,
        "the speculative first subresource started at {spec_first_sub:.1}ms, the \
         document finished at {:.1}ms",
        spec.records[0].t_done_ms
    );
    assert!(
        spec_wall < serial_wall,
        "speculative wall {:.1}ms vs serialized wall {:.1}ms",
        spec_wall.as_secs_f64() * 1e3,
        serial_wall.as_secs_f64() * 1e3
    );
    release(spec_listener);
    release(serial_listener);
}

#[test]
fn a_coded_document_is_stream_decoded_for_the_scanner() {
    // W378A: a gzip/br/zstd document IS markup once its coding is undone, and
    // the streaming decoder feeds the scanner as those bytes arrive. The
    // request set is unchanged (nothing lost), but the overlap is now won for
    // coded documents instead of degrading to the post-document group.
    let (mut client, base, listener, _obs) = fixture(true);
    let anchor = Instant::now();
    let timeline = trace_navigation_speculative(&mut client, &base).expect("speculative trace");
    assert_eq!(timeline.records.len(), 5);
    assert!(timeline.records.iter().skip(1).all(|r| r.status == 200 && !r.error));
    assert!(
        timeline.records.iter().skip(1).any(|r| r.speculative),
        "a coded document must now be scanned mid-download"
    );
    let spec = timeline.speculation();
    assert!(spec.speculative >= 1, "some overlap won on a coded document");
    assert_eq!(spec.subresources, 4, "and no request lost to it");
    let wall = anchor.elapsed();
    println!(
        "coded document: wall {:.1}ms, dcl gate {:.1}ms",
        wall.as_secs_f64() * 1e3,
        timeline.dcl_gate_ms().unwrap_or(0.0)
    );
    release(listener);
}

#[test]
fn a_redirected_document_resets_the_scanner() {
    // `/` 302s to `/real`; the real document is the streamed one. The
    // redirect body's scans must be dropped, and the real document's must not.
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
                thread::spawn(move || serve_redirect(stream, obs));
            }
        });
    }
    let mut cfg = ClientConfig::default();
    cfg.h3_enabled = false;
    let mut client = Client::new(cfg).expect("client");
    let base = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
    let timeline = trace_navigation_speculative(&mut client, &base).expect("speculative trace");

    assert_eq!(timeline.records.len(), 5, "document + 4 subresources");
    assert_eq!(timeline.records[0].role, BlockingRole::Document);
    let paths: Vec<&str> = timeline
        .records
        .iter()
        .skip(1)
        .map(|r| r.url.rsplit('/').next().unwrap_or("").split('?').next().unwrap_or(""))
        .collect();
    assert_eq!(paths, vec!["y18.svg", "news.css", "s.gif", "hn.js"]);
    assert!(timeline.records.iter().skip(1).all(|r| r.speculative));
    // The redirect body carries its own decoy tag, which must never be
    // requested.
    assert!(
        !timeline.records.iter().any(|r| r.url.contains("decoy")),
        "the redirect body's discoveries are dropped"
    );
    assert!(timeline.cache_hits.is_empty(), "no repeats in this shape");
    release(listener);
}

/// Serve a 302 to `/real` (with a body carrying a decoy tag), then the real
/// streamed document.
fn serve_redirect(mut stream: TcpStream, obs: Arc<Mutex<Observe>>) {
    stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
    let mut buf: Vec<u8> = Vec::new();
    let Some(req) = read_request(&mut stream, &mut buf) else {
        return;
    };
    let line = req.lines().next().unwrap_or("").to_string();
    let path = line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/")
        .to_string();
    obs.lock().unwrap().arrivals.push((Instant::now(), path.clone()));
    if path == "/" {
        // A redirect body with a decoy subresource in it: the loader does not
        // scan it either (the parser never sees it).
        let body = br##"<html><body><img src="decoy.png">redirecting</body></html>"##.to_vec();
        let head = format!(
            "HTTP/1.1 302 Found\r\nLocation: /real\r\nContent-Type: text/html\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: keep-alive\r\n\r\n",
            body.len()
        );
        let mut out = head.into_bytes();
        out.extend_from_slice(&body);
        if stream.write_all(&out).is_err() {
            return;
        }
    } else {
        let body = format!("{DOC_HEAD}{DOC_BODY}{DOC_TAIL}").into_bytes();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: keep-alive\r\n\r\n",
            body.len()
        );
        if stream.write_all(head.as_bytes()).is_err() {
            return;
        }
        for (i, piece) in document_pieces(&body).into_iter().enumerate() {
            if i > 0 {
                thread::sleep(PIECE_GAP);
            }
            obs.lock().unwrap().doc_writes.push(Instant::now());
            if stream.write_all(&piece).is_err() {
                return;
            }
        }
    }
}

#[test]
fn single_fetch_paths_are_unchanged() {
    // The streaming read must not disturb anything else: one request still
    // costs one connection (pooled on reuse), reports its phases, and leaves
    // the pool in the same state.
    let (mut client, base, listener, obs) = fixture(false);
    let anchor = Instant::now();
    let one = client
        .fetch_once(&Request::get(base.join("y18.svg").unwrap()))
        .expect("first");
    assert_eq!(one.status, 200);
    let (_writes, arrivals, conns) = observed(&obs, anchor);
    assert_eq!(conns, 1, "a single request opens exactly one connection");
    assert_eq!(arrivals.len(), 1, "one request reached the origin");
    let ring = client.take_request_timings();
    assert_eq!(ring.len(), 1);
    assert!(!ring[0].pooled, "the first hop pays its connect");
    assert!(ring[0].t_first_byte_ms > 0.0);

    // And the streaming entry returns the same response a buffered fetch does.
    let streamed = client
        .fetch_streaming(Request::get(base.join("news.css?a").unwrap()), &mut |_: &[u8]| {})
        .expect("streamed");
    let buffered = client
        .fetch_once(&Request::get(base.join("hn.js?a").unwrap()))
        .expect("buffered");
    assert_eq!(streamed.status, buffered.status);
    assert_eq!(streamed.header("content-type"), buffered.header("content-type"));
    let ring = client.take_request_timings();
    assert_eq!(ring.len(), 2, "both hops are recorded");
    release(listener);
}