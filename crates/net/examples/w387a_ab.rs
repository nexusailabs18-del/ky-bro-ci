//! KYVELIX-W387A: HN latency attribution + streaming A/B harness.
//!
//! Modes (first argument):
//!
//!  * `probe [url]`  — one streamed document fetch; prints every sink chunk
//!    (wall offset, decoded byte count) plus the full W378A phase split
//!    (DNS / TCP / TLS / first byte / headers / transfer / post). This is the
//!    attribution that says WHERE the document's wall clock goes and whether
//!    decoded markup reaches the scanner before the body is complete.
//!  * `nav [url] [runs]` — `runs` fresh `trace_navigation_speculative`
//!    navigations; one machine-readable line per run (doc phases, speculative
//!    starts, overlap, DCL gate, wall). Used for matched A/B: run the process
//!    once per configuration and pair the lines.
//!  * `preconnect` — two-origin A/B on a loopback document whose
//!    `<link rel=preconnect>` names a live HTTPS origin: with preconnect on,
//!    the speculative fetch of that origin reuses the warmed connection
//!    (connect/TLS ≈ 0); with it off it pays the full open. `KYVELIX_NET_PRECONNECT=0`
//!    selects the off arm.
//!  * `he [runs]` — Happy Eyeballs stagger A/B. A loopback fixture is reached
//!    through a scripted resolver that lists a black-holed address first and
//!    the working loopback second, so `t_tcp` is exactly the stagger before the
//!    good address is raced. `KYVELIX_NET_HAPPY_EYEBALLS_MS` selects the delay.
//!
//! The knobs are diagnostic environment switches, read by `net` only:
//! `KYVELIX_NET_STREAM_DECODE=0`, `KYVELIX_NET_PRECONNECT=0`,
//! `KYVELIX_NET_HAPPY_EYEBALLS_MS=<n>`. Defaults are the shipped behaviour
//! (`stream=true`, `preconnect=true`, `150 ms`).

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use net::dns::{DnsCache, DnsFailure, DnsRecord, DnsResolver};
use net::hn_timeline::trace_navigation_speculative;
use net::{Client, ClientConfig, Request};
use url::Url;

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "probe".into());
    let arg = std::env::args().nth(2);
    match mode.as_str() {
        "probe" => probe(
            &arg.unwrap_or_else(|| "https://news.ycombinator.com/".into()),
        ),
        "nav" => nav(
            &arg.unwrap_or_else(|| "https://news.ycombinator.com/".into()),
            std::env::args()
                .nth(3)
                .and_then(|s| s.parse().ok())
                .unwrap_or(1),
        ),
        "preconnect" => preconnect_ab(),
        "he" => he_ab(std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(1)),
        other => {
            eprintln!("unknown mode {other:?} (probe|nav|preconnect|he)");
            std::process::exit(2);
        }
    }
}

fn client_config() -> ClientConfig {
    let mut cfg = ClientConfig::default();
    cfg.h3_enabled = false; // reproducible TCP/ALPN(h2) request graph
    cfg
}

fn probe(url: &str) {
    let url = Url::parse(url).expect("url");
    let mut client = Client::new(client_config()).expect("client");
    let start = Instant::now();
    let mut sink = |chunk: &[u8]| {
        let ms = start.elapsed().as_secs_f64() * 1e3;
        println!("SINK {ms:.2}ms {}B", chunk.len());
    };
    let started = start;
    let resp = client
        .fetch_streaming(Request::get(url), &mut sink)
        .expect("streaming fetch");
    let wall = started.elapsed().as_secs_f64() * 1e3;
    println!(
        "DOC status={} body={}B wall={wall:.2}ms",
        resp.status,
        resp.body.len()
    );
    for t in client.take_request_timings() {
        println!(
            "PHASE {} dns={:.2} tcp={:.2} tls={:.2} firstbyte={:.2} headers={:.2} xfer={:.2} post={:.2} total={:.2} tls_resumed={}",
            t.url,
            t.t_dns_ms,
            t.t_tcp_ms,
            t.t_tls_ms,
            t.t_first_byte_ms,
            t.t_headers_ms,
            t.t_transfer_ms,
            t.t_post_ms,
            t.t_total_ms,
            t.tls_resumed
        );
    }
}

fn nav(url: &str, runs: usize) {
    let url = Url::parse(url).expect("url");
    for run in 0..runs.max(1) {
        let mut client = Client::new(client_config()).expect("client");
        let started = Instant::now();
        let timeline = trace_navigation_speculative(&mut client, &url).expect("navigation");
        let wall = started.elapsed().as_secs_f64() * 1e3;
        let doc = &timeline.records[0];
        let spec = timeline.speculation();
        let earliest = spec.earliest_t_start_ms.unwrap_or(f64::NAN);
        let dcl = timeline.dcl_gate_ms().unwrap_or(f64::NAN);
        let doc_phase = |field: fn(&net::hn_timeline::HopRecord) -> f64| field(doc);
        println!(
            "NAV run={run} wall={wall:.2} doc_total={:.2} doc_start={:.2} doc_fb_wall={:.2} spec={}/{} started_before={} earliest={earliest:.2} doc_done={:.2} overlap={:.2} dcl={dcl:.2} connects={}",
            doc_phase(|r| r.t_done_ms),
            doc.t_start_ms,
            doc.t_first_byte_ms,
            spec.speculative,
            spec.subresources,
            spec.started_before_doc,
            spec.doc_t_done_ms,
            spec.overlap_ms,
            timeline
                .records
                .iter()
                .filter(|r| r.order > 0)
                .map(|r| r.t_connect_ms)
                .sum::<f64>(),
        );
        // Full per-hop attribution, useful when a line needs explaining.
        if std::env::var_os("W387A_VERBOSE").is_some() {
            for r in &timeline.records {
                println!(
                    "  REC ord={} role={} start={:.2} done={:.2} connect={:.2} tls={:.2} spec={} off={}",
                    r.order,
                    r.role.label(),
                    r.t_start_ms,
                    r.t_done_ms,
                    r.t_connect_ms,
                    r.t_tls_ms,
                    r.speculative,
                    r.discovered_at_offset
                );
            }
        }
    }
}

/// Serve `first`, sleep `delay`, then `second` inside ONE Content-Length body.
/// The client's sink sees `first` while the server is still thinking, which is
/// how a real document hides a preconnect warm-up behind its own transfer.
fn serve_streamed_html(first: Vec<u8>, second: Vec<u8>, delay: Duration) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (first, second) = (first.clone(), second.clone());
            thread::spawn(move || {
                let mut s = stream;
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let len = first.len() + second.len();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                );
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(&first);
                let _ = s.flush();
                if !second.is_empty() {
                    thread::sleep(delay);
                    let _ = s.write_all(&second);
                    let _ = s.flush();
                }
            });
        }
    });
    port
}

fn preconnect_ab() {
    // The document lives on loopback; the subresource origin is the live HN
    // host. A preconnect hint discovered in the (plaintext, tiny) document
    // warms HN on the worker's shared pool before the <img> is fetched.
    let origin = "https://news.ycombinator.com";
    // The head (with the hint) arrives immediately; the <img> arrives 400 ms
    // later, so the document's own transfer hides the warm-up exactly like a
    // real page's parse/download would.
    let first = format!(
        "<html><head><link rel=\"preconnect\" href=\"{origin}\">"
    );
    let second = format!("</head><body><img src=\"{origin}/y18.svg\"></body></html>");
    let port = serve_streamed_html(
        first.into_bytes(),
        second.into_bytes(),
        Duration::from_millis(400),
    );
    let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
    let mut client = Client::new(client_config()).expect("client");
    let started = Instant::now();
    let timeline = trace_navigation_speculative(&mut client, &url).expect("navigation");
    let wall = started.elapsed().as_secs_f64() * 1e3;
    let img = timeline
        .records
        .iter()
        .find(|r| r.order > 0)
        .expect("subresource record");
    println!(
        "PRECONNECT enabled={} wall={wall:.2} img_start={:.2} img_done={:.2} img_connect={:.2} img_tls={:.2} img_pooled={} spec={}/{}",
        net::preload::preconnect_enabled(),
        img.t_start_ms,
        img.t_done_ms,
        img.t_connect_ms,
        img.t_tls_ms,
        img.pooled,
        timeline.speculation().speculative,
        timeline.speculation().subresources,
    );
}

/// Scripted resolver: every lookup returns `first` then `second`.
struct TwoAddrResolver {
    addrs: Vec<SocketAddr>,
}

impl DnsResolver for TwoAddrResolver {
    fn resolve(&self, _host: &str, _port: u16) -> Result<Vec<DnsRecord>, DnsFailure> {
        Ok(self
            .addrs
            .iter()
            .map(|a| DnsRecord {
                addr: *a,
                ttl: Duration::from_secs(60),
            })
            .collect())
    }
}

fn he_ab(runs: usize) {
    // The good address is a loopback listener; the bad one is chosen to drop
    // (not refuse) a SYN so the race waits the full stagger before the good
    // attempt starts. Override with W387A_BAD_ADDR.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let good = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut s: TcpStream = stream;
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });
    let bad: SocketAddr = std::env::var("W387A_BAD_ADDR")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| SocketAddr::new(IpAddr::V4("10.255.255.1".parse().unwrap()), 9));
    let resolver = Arc::new(TwoAddrResolver {
        addrs: vec![bad, good],
    });
    let url = Url::parse(&format!("http://he.test:{}/", good.port())).unwrap();
    for run in 0..runs.max(1) {
        let mut client = Client::new(client_config()).expect("client");
        client.set_dns_cache(DnsCache::new(resolver.clone(), net::dns::DnsConfig::default()));
        let started = Instant::now();
        let (resp, _redirects) = client.fetch(Request::get(url.clone())).expect("fetch");
        let wall = started.elapsed().as_secs_f64() * 1e3;
        let t = client
            .take_request_timings()
            .pop()
            .expect("one hop timing");
        println!(
            "HE run={run} wall={wall:.2} dns={:.2} tcp={:.2} tls={:.2} firstbyte={:.2} total={:.2} status={} stagger_ms={:?}",
            t.t_dns_ms,
            t.t_tcp_ms,
            t.t_tls_ms,
            t.t_first_byte_ms,
            t.t_total_ms,
            resp.status,
            std::env::var("KYVELIX_NET_HAPPY_EYEBALLS_MS").unwrap_or_else(|_| "150".into()),
        );
    }
}