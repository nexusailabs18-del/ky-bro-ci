//! KYVELIX-W343A: the HN resource critical path, hermetic.
//!
//! Boots an HTTP/1.1 fixture whose document is HN-shaped (favicon link +
//! render-blocking stylesheet + `rel=alternate` + repeated sparse-gif
//! images + a tail script) and drives [`net::trace_navigation`] through it.
//! The assertions pin the network side of the critical path:
//!
//!  * request order is document order (document, then each discovered
//!    subresource in the order the parser reaches it),
//!  * no subresource starts before the document's first byte (a subresource
//!    cannot be issued before the document arrives),
//!  * repeated URLs are in-tab cache hits, never re-requests,
//!  * the first hop pays connect/TLS-ish cost and the rest ride the pooled
//!    keep-alive connection,
//!  * the DCL gate covers exactly the document, the transitively-relevant
//!    stylesheet and the parser-blocking script — and nothing else, and
//!  * the `load` gate is the last issued request.
//!
//! Deliberately separate from the live example (`examples/w343a_hn.rs`): the
//! numbers there move with the network, the invariants here do not.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

use net::hn_timeline::{trace_navigation, trace_navigation_serialized, BlockingRole};
use net::{Client, ClientConfig, RequestTiming};
use url::Url;

/// Per-route server think time, so "when did the response arrive" is a
/// distinguishable number per request rather than measurement noise.
const DOC_DELAY: Duration = Duration::from_millis(40);
const CSS_DELAY: Duration = Duration::from_millis(90);
const JS_DELAY: Duration = Duration::from_millis(50);
const ICON_DELAY: Duration = Duration::from_millis(15);
const IMG_DELAY: Duration = Duration::from_millis(5);

/// HN's 2026 document shape: favicon + stylesheet in the head, the RSS
/// `alternate` (never fetched), the logo image, two sparse-gif spacers, and
/// the only script after `</body>`.
fn fixture_body() -> Vec<u8> {
    br##"<html><head><meta name="referrer" content="origin"><meta name="viewport" content="width=device-width, initial-scale=1.0"><link rel="icon" href="y18.svg"><link rel="stylesheet" type="text/css" href="news.css?nWNYcQ7X3845HJabfmRR"><link rel="alternate" type="application/rss+xml" title="RSS" href="rss"><title>Hacker News</title></head><body><center><table id="hnmain" border="0" cellpadding="0" cellspacing="0" width="85%" bgcolor="#f6f6ef"><tr><td bgcolor="#ff6600"><table border="0"><tr><td><a href="http://127.0.0.1"><img src="y18.svg" width="18" height="18"></a></td></tr></table></td></tr><tr><td><img src="s.gif" height="1" width="14"></td></tr><tr><td><img src="s.gif" height="10" width="0"></td></tr><tr><td><span class="subtext"><a href="item?id=1">comments</a></span></td></tr></table></center></body><script type="text/javascript" src="hn.js?nWNYcQ7X3845HJabfmRR"></script></html>"##.into()
}

fn serve(mut stream: TcpStream) {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok();
    let mut buf: Vec<u8> = Vec::new();
    loop {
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
        let (status, ctype, body, delay): (u16, &str, Vec<u8>, Duration) = if path == "/" {
            (200, "text/html; charset=utf-8", fixture_body(), DOC_DELAY)
        } else if path == "/news.css" {
            (
                200,
                "text/css; charset=utf-8",
                b".hnmain { width: 85%; }".to_vec(),
                CSS_DELAY,
            )
        } else if path == "/hn.js" {
            (
                200,
                "text/javascript; charset=utf-8",
                b"document.getElementById('hnmain');".to_vec(),
                JS_DELAY,
            )
        } else if path == "/y18.svg" {
            (
                200,
                "image/svg+xml",
                b"<svg xmlns='http://www.w3.org/2000/svg' width='18' height='18'/>".to_vec(),
                ICON_DELAY,
            )
        } else if path == "/s.gif" {
            (
                200,
                "image/gif",
                b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\x00\x00\x00!".to_vec(),
                IMG_DELAY,
            )
        } else if line.starts_with("HEAD") {
            // HEAD is answered, but with no body: a HEAD-shaped probe must
            // not be mistaken for a resource.
            (200, "text/html; charset=utf-8", Vec::new(), Duration::ZERO)
        } else {
            (404, "text/plain", b"nope".to_vec(), Duration::ZERO)
        };
        if !line.starts_with("HEAD") {
            thread::sleep(delay);
        }
        let head = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: max-age=31104000\r\nConnection: keep-alive\r\n\r\n",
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
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
}

fn content_length(head: &str) -> Option<usize> {
    head.lines().find_map(|l| {
        let (n, v) = l.split_once(':')?;
        (n.eq_ignore_ascii_case("content-length"))
            .then(|| v.trim().parse::<usize>().ok())
            .flatten()
    })
}

/// The fixture + a client wired to it: `(client, base_url, listener)`.
fn fixture() -> (Client, Url, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
    let port = listener.local_addr().expect("fixture addr").port();
    let handle = listener.try_clone().expect("clone listener");
    thread::spawn(move || {
        for stream in handle.incoming().flatten() {
            thread::spawn(move || serve(stream));
        }
    });
    let mut cfg = ClientConfig::default();
    // TCP paths only: the QUIC upgrade is advisory and is not what this test
    // is about (the trace_navigation API is transport-agnostic).
    cfg.h3_enabled = false;
    let client = Client::new(cfg).expect("client");
    (client, Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap(), listener)
}

/// Release the fixture's accept loop at the end of a test.
fn release(listener: TcpListener) {
    if let Ok(s) = TcpStream::connect_timeout(&listener.local_addr().unwrap(), Duration::from_millis(200)) {
        let _ = s.shutdown(Shutdown::Write);
    }
}

fn trace() -> (net::Timeline, Client, TcpListener) {
    let (mut client, base, listener) = fixture();
    let timeline = trace_navigation(&mut client, &base).expect("navigation trace");
    (timeline, client, listener)
}

#[test]
fn issues_requests_in_document_order() {
    let (timeline, _client, listener) = trace();
    let base = timeline.base.trim_end_matches('/').to_string();
    // Path+query in issue order — the document first, then each discovered
    // subresource in the order the parser reaches it.
    let issued: Vec<String> = timeline
        .records
        .iter()
        .map(|r| r.url[base.len()..].to_string())
        .collect();
    assert_eq!(
        issued,
        vec![
            "/".to_string(),                              // the navigation document
            "/y18.svg".to_string(),                       // head: favicon link
            "/news.css?nWNYcQ7X3845HJabfmRR".to_string(), // head: stylesheet
            "/s.gif".to_string(),                         // body: first spacer image
            "/hn.js?nWNYcQ7X3845HJabfmRR".to_string(),    // tail: the script
        ],
        "document order, with `rel=alternate` not fetched at all"
    );
    assert_eq!(
        timeline.records.iter().map(|r| r.role).collect::<Vec<_>>(),
        vec![
            BlockingRole::Document,
            BlockingRole::Icon,
            BlockingRole::RenderBlockingStylesheet,
            BlockingRole::Image,
            BlockingRole::ParserBlockingScript,
        ]
    );
    // The repeated logo image and the repeated spacer are cache hits.
    let hits: Vec<(String, BlockingRole)> = timeline
        .cache_hits
        .iter()
        .map(|(u, r)| (u[base.len()..].to_string(), *r))
        .collect();
    assert_eq!(
        hits,
        vec![
            ("/y18.svg".to_string(), BlockingRole::Image),
            ("/s.gif".to_string(), BlockingRole::Image),
        ],
        "a URL the tab already holds is never re-requested"
    );
    assert!(timeline.records.iter().all(|r| r.status == 200 && !r.error));
    assert!(timeline.records.iter().all(|r| r.hops == 1));
    release(listener);
}

#[test]
fn subresources_start_after_the_document_first_byte() {
    let (timeline, _client, listener) = trace();
    let doc = &timeline.records[0];
    assert_eq!(doc.role, BlockingRole::Document);
    for rec in timeline.records.iter().skip(1) {
        assert!(
            rec.t_start_ms >= doc.t_first_byte_ms,
            "{} issued at {:.1}ms, before the document's first byte at {:.1}ms",
            rec.url,
            rec.t_start_ms,
            doc.t_first_byte_ms
        );
    }
    release(listener);
}

#[test]
fn concurrent_group_fans_out_and_reuses_pooled_connections() {
    // KYVELIX-W351A: a browser's subresource burst is issued concurrently, so
    // the HTTP/1.1 group fans out over one connection PER request (up to six
    // per origin, Chrome's `kMaxConnectionsPerOrigin`) instead of serializing
    // on the document's keep-alive. The document still pays the only real
    // connect setup the group does not reuse, the group's first member rides
    // the pooled socket, and the sockets the group opened are left idle for
    // the next burst.
    let (timeline, mut client, listener) = trace();
    let doc = &timeline.records[0];
    assert_eq!(doc.role, BlockingRole::Document);
    assert!(doc.t_connect_ms > 0.0, "document hop must pay connect: {doc:?}");

    let pooled: Vec<bool> = timeline.records.iter().map(|r| r.pooled).collect();
    assert_eq!(
        pooled,
        vec![false, true, false, false, false],
        "the first subresource reuses the document's keep-alive; the rest of \
         the concurrent group opens its own connections (loopback connects are \
         µs, so their connect phase stays small)"
    );
    for rec in timeline.records.iter().skip(2) {
        assert!(
            rec.t_connect_ms < 5.0 && rec.t_tls_ms < 1.0,
            "fan-out hop {} still shows connect {:.2}ms / tls {:.2}ms",
            rec.url,
            rec.t_connect_ms,
            rec.t_tls_ms
        );
    }
    assert!(
        pooled[1],
        "the group's first member must ride the pooled connection the \
         document opened"
    );
    // The sockets the group opened are pooled: the next request to the origin
    // reuses one instead of paying another connect.
    let base: Url = timeline.base.parse().expect("base url");
    let css = base.join("news.css?nWNYcQ7X3845HJabfmRR").unwrap();
    let resp = client
        .fetch_once(&net::Request::get(css.clone()))
        .expect("follow-up fetch");
    assert_eq!(resp.status, 200);
    let ring = client.take_request_timings();
    let follow_up = ring.last().expect("the follow-up hop's record");
    assert!(
        follow_up.pooled,
        "the group's connections are idle in the pool: {:?}",
        ring.last()
    );
    assert!(follow_up.t_connect_ms < 5.0, "no fresh connect on reuse");
    release(listener);
}

#[test]
fn subresources_overlap_in_the_concurrent_group() {
    // KYVELIX-W351A: the W343A regression, inverted. Before the fix the
    // driver issued one `fetch_once` at a time, so every subresource started
    // only after its predecessor finished (icon 1005ms → css 1250ms → gif
    // 1495ms → script 1741ms on the live HN page). A browser's loader issues
    // everything the parser has reached at once; this pins that overlap and
    // compares it against the serialized driver over the same fixture.
    let (concurrent, mut client, listener) = trace();
    let base: Url = concurrent.base.parse().expect("base url");
    let serialized = trace_navigation_serialized(&mut client, &base).expect("serialized navigation");

    let doc_first_byte = concurrent.records[0].t_first_byte_ms;
    let starts: Vec<f64> = concurrent.records.iter().skip(1).map(|r| r.t_start_ms).collect();
    // ONE issue instant for the whole group: no member waits for another's
    // completion to be written.
    let spread = starts.iter().cloned().fold(f64::NAN, f64::max)
        - starts.iter().cloned().fold(f64::NAN, f64::min);
    assert!(
        spread < 1.0,
        "the group is issued as one unit: starts {starts:?} spread {spread:.2}ms"
    );
    for rec in concurrent.records.iter().skip(1) {
        assert!(
            rec.t_start_ms >= doc_first_byte,
            "{} issued at {:.1}ms, before the document's first byte at {:.1}ms",
            rec.url,
            rec.t_start_ms,
            doc_first_byte
        );
    }
    // The server's per-route think times now OVERLAP: no subresource waits for
    // another subresource's completion to be written. (The document itself is
    // excluded on purpose — a subresource cannot be issued before the parser
    // has the document, which is exactly what
    // `subresources_start_after_the_document_first_byte` pins.)
    let subs: Vec<&net::HopRecord> = concurrent.records.iter().skip(1).collect();
    assert_eq!(subs.len(), 4, "icon, stylesheet, image, script");
    for pair in subs.windows(2) {
        assert!(
            pair[1].t_start_ms < pair[0].t_done_ms,
            "{} starts at {:.2}ms, but {} only finished at {:.2}ms — still serial",
            pair[1].url,
            pair[1].t_start_ms,
            pair[0].url,
            pair[0].t_done_ms
        );
    }
    // Same document, same client, serialized driver: strictly later starts.
    let serial_starts: Vec<f64> =
        serialized.records.iter().skip(1).map(|r| r.t_start_ms).collect();
    for pair in serialized.records.windows(2).skip(1) {
        assert!(
            pair[1].t_start_ms >= pair[0].t_done_ms - 1.0,
            "serialized: {} starts at {:.2}ms but {} finished at {:.2}ms",
            pair[1].url,
            pair[1].t_start_ms,
            pair[0].url,
            pair[0].t_done_ms
        );
    }
    // The concurrent group's critical path is the slowest member, not the
    // sum of all of them: the icon (15ms) + css (90ms) + image (5ms) delay
    // no longer add up to ~110ms of pure server think time.
    let concurrent_load = concurrent.load_gate_ms().expect("a load gate");
    let serial_load = serialized.load_gate_ms().expect("a load gate");
    assert!(
        concurrent_load < serial_load,
        "overlap must shorten the load gate: {concurrent_load:.1}ms concurrent \
         vs {serial_load:.1}ms serialized"
    );
    let serial_first = serial_starts.iter().cloned().fold(f64::INFINITY, f64::min);
    let serial_last = serialized
        .records
        .iter()
        .skip(1)
        .map(|r| r.t_start_ms)
        .fold(f64::NEG_INFINITY, f64::max);
    assert!(
        serial_last >= serial_first + 40.0,
        "the serialized driver must actually serialize: first sub at \
         {serial_first:.1}ms, last at {serial_last:.1}ms"
    );
    assert_eq!(concurrent.records.len(), serialized.records.len());
    assert_eq!(
        concurrent
            .records
            .iter()
            .map(|r| r.role)
            .collect::<Vec<_>>(),
        serialized.records.iter().map(|r| r.role).collect::<Vec<_>>(),
        "issue order and blocking roles are unchanged by concurrency"
    );
    release(listener);
}

#[test]
fn concurrent_records_keep_document_order_and_identical_answers() {
    // Concurrency must not change WHICH requests go out, in what order they
    // are recorded, or what they answer — only when they were issued.
    let (concurrent, mut client, listener) = trace();
    let base: Url = concurrent.base.parse().expect("base url");
    let serialized = trace_navigation_serialized(&mut client, &base).expect("serialized navigation");
    for (a, b) in concurrent.records.iter().zip(serialized.records.iter()) {
        assert_eq!(a.order, b.order);
        assert_eq!(a.url, b.url);
        assert_eq!(a.role, b.role);
        assert_eq!(a.status, b.status, "{}", a.url);
        assert_eq!(a.bytes, b.bytes, "{}", a.url);
        assert_eq!(a.error, b.error, "{}", a.url);
    }
    assert_eq!(
        concurrent.cache_hits.iter().map(|(u, _)| u).collect::<Vec<_>>(),
        serialized.cache_hits.iter().map(|(u, _)| u).collect::<Vec<_>>(),
        "the same repeats are cache hits either way"
    );
    release(listener);
}

#[test]
fn dcl_gate_covers_document_css_and_script_only() {
    let (timeline, _client, listener) = trace();
    let deps = timeline.blocking_deps();
    let mut blocking: Vec<BlockingRole> = deps
        .iter()
        .filter(|d| d.gates_dcl)
        .map(|d| d.role)
        .collect();
    blocking.sort_by_key(|r| r.label());
    let mut expect = vec![
        BlockingRole::Document,
        BlockingRole::RenderBlockingStylesheet,
        BlockingRole::ParserBlockingScript,
    ];
    expect.sort_by_key(|r| r.label());
    assert_eq!(
        blocking, expect,
        "the DCL gate is the document + the transitively-relevant stylesheet + the tail script"
    );
    let non_blocking: Vec<BlockingRole> = deps
        .iter()
        .filter(|d| !d.gates_dcl)
        .map(|d| d.role)
        .collect();
    let mut non_blocking_sorted = non_blocking.clone();
    non_blocking_sorted.sort_by_key(|r| r.label());
    let mut expect_non = vec![BlockingRole::Icon, BlockingRole::Image];
    expect_non.sort_by_key(|r| r.label());
    assert_eq!(
        non_blocking_sorted, expect_non,
        "icon and image gate neither DCL nor first paint"
    );
    let gate: f64 = timeline.dcl_gate_ms().expect("a DCL gate");
    assert_eq!(gate, timeline.load_gate_ms().expect("a load gate"),
        "the parser-blocking tail script is both the DCL and the load gate here");
    let script = timeline
        .records
        .iter()
        .find(|r| r.role == BlockingRole::ParserBlockingScript)
        .unwrap();
    assert!((gate - script.t_done_ms).abs() < 1e-6);
    assert!(gate > doc_done(&timeline), "DCL gate exceeds the document finish");
    let log = timeline.blocking_log().join("\n");
    assert!(log.contains("gates DCL transitively"), "log: {log}");
    assert!(log.contains("gates DCL directly"), "log: {log}");
    assert!(log.contains("non-render-blocking: occupies the connection"), "log: {log}");
    assert!(log.contains(&format!("dcl_gate={gate:.1}ms")), "log: {log}");
    release(listener);
}

#[test]
fn stylesheet_alone_does_not_gate_dcl() {
    // Same document shape minus the tail script: the stylesheet becomes
    // paint-only, exactly like a page whose only late requests are images.
    let (mut client, base, listener) = fixture();
    let mut timeline = trace_navigation(&mut client, &base).expect("navigation trace");
    timeline
        .records
        .retain(|r| r.role != BlockingRole::ParserBlockingScript);
    let deps = timeline.blocking_deps();
    let css = deps
        .iter()
        .find(|d| d.role == BlockingRole::RenderBlockingStylesheet)
        .expect("css dep");
    assert!(!css.gates_dcl, "no later parser-blocking request → CSS is paint-only");
    let gate: f64 = timeline.dcl_gate_ms().expect("a DCL gate");
    assert!((gate - doc_done(&timeline)).abs() < 1e-6);
    // The remaining non-blocking request still gates `load`.
    let load: f64 = timeline.load_gate_ms().expect("a load gate");
    let last: f64 = timeline
        .records
        .iter()
        .map(|r| r.t_done_ms)
        .fold(0.0_f64, f64::max);
    assert!((load - last).abs() < 1e-6, "load gate is the last issued request");
    assert!(load >= css.t_done_ms, "CSS still gates `load`");
    release(listener);
}

#[test]
fn phase_split_is_consistent() {
    let (timeline, _client, listener) = trace();
    for rec in &timeline.records {
        assert!(
            rec.t_first_byte_ms <= rec.t_done_ms + 1e-9,
            "{}: first byte {:.2}ms after done {:.2}ms",
            rec.url,
            rec.t_first_byte_ms,
            rec.t_done_ms
        );
        assert!(
            rec.t_start_ms <= rec.t_first_byte_ms,
            "{}: request starts after its first byte",
            rec.url
        );
        assert!(
            rec.t_queued_ms >= 0.0 && rec.t_connect_ms >= 0.0 && rec.t_tls_ms >= 0.0,
            "{}: negative phase split",
            rec.url
        );
        assert!(
            rec.t_first_byte_hop_ms >= 0.0 && rec.t_rest_ms >= 0.0,
            "{}: negative hop phase",
            rec.url
        );
    }
    release(listener);
}

#[test]
fn serialized_driver_still_serializes_the_reference_case() {
    // KYVELIX-W351A: the A/B baseline. `trace_navigation_serialized` keeps
    // the pre-W351A driver shape — one `fetch_once` per subresource — so the
    // overlap the concurrent driver gains is measurable, not asserted from a
    // comment: every member starts at or after the previous one's finish.
    let (timeline, _client, listener) = trace_serialized();
    for pair in timeline.records.windows(2) {
        assert!(
            pair[1].t_start_ms >= pair[0].t_done_ms - 1.0,
            "{} starts at {:.2}ms, before {} finished at {:.2}ms",
            pair[1].url,
            pair[1].t_start_ms,
            pair[0].url,
            pair[0].t_done_ms
        );
    }
    release(listener);
}

fn trace_serialized() -> (net::Timeline, Client, TcpListener) {
    let (mut client, base, listener) = fixture();
    let timeline = trace_navigation_serialized(&mut client, &base).expect("navigation trace");
    (timeline, client, listener)
}

fn doc_done(timeline: &net::Timeline) -> f64 {
    timeline
        .records
        .iter()
        .find(|r| r.role == BlockingRole::Document)
        .map(|r| r.t_done_ms)
        .unwrap_or(0.0)
}

/// The W339A ring is what the timeline's phase split is built from; assert
/// the shape of the snapshot type the module consumes stays what it expects.
#[test]
fn request_timing_snapshot_shape_is_consumable() {
    let hop = RequestTiming {
        method: "GET".into(),
        url: "http://127.0.0.1/news.css?nWNYcQ7X3845HJabfmRR".into(),
        status: 200,
        error: false,
        t_queued_ms: 0.4,
        t_connect_ms: 0.1,
        t_tls_ms: 0.0,
        t_dns_ms: 0.0,
        t_tcp_ms: 0.1,
        t_first_byte_ms: 88.0,
        t_headers_ms: 0.0,
        t_transfer_ms: 0.0,
        t_post_ms: 0.0,
        t_total_ms: 91.0,
        pooled: true,
        stale_retry: false,
        h3: false,
        redirect_index: 0,
        redirected: false,
        tls_resumed: false,
        lna_preflight_ms: 0.0,
    };
    let rec = net::HopRecord::new(
        2,
        BlockingRole::RenderBlockingStylesheet,
        &Url::parse("http://127.0.0.1/news.css?nWNYcQ7X3845HJabfmRR").unwrap(),
        40.0,
        150.0,
        1,
        200,
        false,
        body_len(),
        Some(&hop),
    );
    assert!(rec.pooled);
    assert!(rec.t_first_byte_ms > rec.t_start_ms + 80.0);
    assert!(rec.t_rest_ms > 0.0);
    assert_eq!(rec.t_connect_ms, 0.1);
    // The ring's clock starts *inside* `fetch_once` (after the client's entry
    // work), so the measured wall gap is at least the ring's own hop total.
    assert!(rec.t_done_ms - rec.t_start_ms >= hop.t_total_ms);
}

fn body_len() -> usize {
    23
}

/// The fixture itself must behave like HN on the wire: keep-alive, per-route
/// think time, and no redirect.
#[test]
fn fixture_serves_hn_shape_over_keep_alive() {
    let (mut client, base, listener) = fixture();
    let doc = client
        .fetch(net::Request::get(base.clone()))
        .expect("document fetch")
        .0;
    assert_eq!(doc.status, 200);
    assert!(doc.keep_alive, "fixture must keep the connection open");
    assert!(doc.header("content-type").is_some_and(|v| v.starts_with("text/html")));
    let html = String::from_utf8_lossy(&doc.body);
    assert!(html.contains("news.css?nWNYcQ7X3845HJabfmRR"));
    assert!(html.contains("hn.js?nWNYcQ7X3845HJabfmRR"));
    // A subresource on the SAME connection must not re-negotiate.
    let css = client
        .fetch_once(&net::Request::get(
            base.join("news.css?nWNYcQ7X3845HJabfmRR").unwrap(),
        ))
        .expect("css fetch");
    assert_eq!(css.status, 200);
    assert_eq!(css.body.len(), 23, "fixture's stylesheet body length");
    release(listener);
}

/// Sanity on the exported timing ring the module drains.
#[test]
fn timing_ring_drains_per_request() {
    let (mut client, base, listener) = fixture();
    client.clear_request_timings();
    let timeline = trace_navigation(&mut client, &base).expect("navigation trace");
    // `trace_navigation` drains the W339A ring after every request so each
    // record keeps its own phase split: nothing may be left over.
    let ring = client.take_request_timings();
    assert!(
        ring.is_empty(),
        "leftover W339A ring entries: {}",
        ring.len()
    );
    assert_eq!(timeline.records.len(), 5);
    assert!(!timeline.cache_hits.is_empty());
    release(listener);
}