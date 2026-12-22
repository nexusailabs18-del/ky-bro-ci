//! KYVELIX-W339A: loopback profiler for the per-request timing surface.
//!
//! Boots an in-process HTTP/1.1 fixture (with scriptable think time,
//! redirects and an LNA preflight answer), drives the REAL `net::Client` fetch
//! path against it, and prints one row per recorded hop plus the aggregate
//! wait-breakdown table. This is the human-readable surface of
//! `Client::request_timings` / `Client::wait_breakdown`: the same numbers the
//! crate's integration tests assert on.
//!
//! ```text
//! cargo run -p net --example w339a_timing
//! ```

use std::io::{Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use net::dns::{DnsCache, DnsFailure, DnsRecord, DnsResolver};
use net::fetch_metadata::{FetchDest, FetchMetadata, FetchMode, Origin};
use net::{Client, ClientConfig, Request};
use url::Url;

/// Server think time on the `/slow` route.
const SLOW_DELAY: Duration = Duration::from_millis(200);

/// The LNA preflight's (`OPTIONS`) think time — the queue-delay demo route.
const LNA_DELAY: Duration = Duration::from_millis(300);

fn main() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
    let port = listener.local_addr().expect("fixture addr").port();
    let handle = listener.try_clone().expect("clone listener");
    thread::spawn(move || {
        for stream in handle.incoming().flatten() {
            thread::spawn(move || serve(stream));
        }
    });

    let mut client = Client::new(ClientConfig::default()).expect("client");
    let base = format!("http://127.0.0.1:{port}");

    // A redirect-following fetch (2 hops), a pooled re-fetch, and two slow
    // hops — the mix the wait table is meant to explain.
    client
        .fetch(Request::get(Url::parse(&format!("{base}/go")).unwrap()))
        .expect("redirect fetch");
    client
        .fetch_once(&Request::get(Url::parse(&format!("{base}/")).unwrap()))
        .expect("pooled re-fetch");
    for _ in 0..2 {
        client
            .fetch(Request::get(Url::parse(&format!("{base}/slow")).unwrap()))
            .expect("slow fetch");
    }

    let timings = client.take_request_timings();
    let breakdown = net::wait_breakdown(&timings);

    println!("KYVELIX-W339A/W378A per-hop timing ({} hops)", timings.len());
    println!(
        "{:<6} {:<4} {:>8} {:>7} {:>7} {:>7} {:>8} {:>8} {:>8} {:>7} {:>8} {:>6} {:>3} {:>5}",
        "method", "st", "queued", "connect", "dns", "tcp", "tls", "firstbyte", "headers", "xfer",
        "total", "pooled", "red", "resum"
    );
    for t in &timings {
        // BEFORE (W339A attribution): connect was DNS+TCP and t_first_byte
        // spanned connect+TLS+server think. AFTER (W378A): disjoint phases.
        let legacy_first = t.t_connect_ms + t.t_tls_ms + t.t_first_byte_ms;
        println!(
            "{:<6} {:<4} {:>7.2} {:>6.2} {:>6.2} {:>6.2} {:>7.2} {:>7.2} {:>7.2} {:>6.2} {:>7.2} {:>6} {:>3} {:>5}",
            t.method,
            t.status,
            t.t_queued_ms,
            t.t_connect_ms,
            t.t_dns_ms,
            t.t_tcp_ms,
            t.t_tls_ms,
            t.t_first_byte_ms,
            t.t_headers_ms,
            t.t_transfer_ms,
            t.t_total_ms,
            t.pooled,
            t.redirect_index,
            t.tls_resumed,
        );
        let _ = legacy_first;
        if t.lna_preflight_ms >= 0.01 {
            println!("       (lna preflight: {:.2}ms)", t.lna_preflight_ms);
        }
    }

    println!("\nwait breakdown ({} requests)", breakdown.requests);
    println!("  avg  queued={:.2} connect={:.2} (dns={:.2} tcp={:.2}) tls={:.2} first_byte={:.2} headers={:.2} xfer={:.2} post={:.2} total={:.2}ms",
        breakdown.avg_queued_ms,
        breakdown.avg_connect_ms,
        breakdown.avg_dns_ms,
        breakdown.avg_tcp_ms,
        breakdown.avg_tls_ms,
        breakdown.avg_first_byte_ms,
        breakdown.avg_headers_ms,
        breakdown.avg_transfer_ms,
        breakdown.avg_post_ms,
        breakdown.avg_total_ms);
    println!("  p95  queued={:.2} connect={:.2} tls={:.2} first_byte={:.2} headers={:.2} xfer={:.2} total={:.2}ms",
        breakdown.p95_queued_ms,
        breakdown.p95_connect_ms,
        breakdown.p95_tls_ms,
        breakdown.p95_first_byte_ms,
        breakdown.p95_headers_ms,
        breakdown.p95_transfer_ms,
        breakdown.p95_total_ms);
    let n = timings.len().max(1) as f64;
    let legacy_first: f64 = timings
        .iter()
        .map(|t| t.t_connect_ms + t.t_tls_ms + t.t_first_byte_ms)
        .sum::<f64>()
        / n;
    let split_first: f64 = timings.iter().map(|t| t.t_first_byte_ms).sum::<f64>() / n;
    println!(
        "  attribution  legacy_first_byte={:.2}ms -> handoff_first_byte={:.2}ms (connect/tls no longer double-counted)",
        legacy_first, split_first
    );
    println!("  dominant={} queued_dominant_share={:.0}% pooled_share={:.0}% redirects={} tls_resumed={:.0}%",
        breakdown.dominant,
        breakdown.queued_dominant_share * 100.0,
        breakdown.pooled_share * 100.0,
        breakdown.redirect_hops,
        breakdown.tls_resumed_share * 100.0);

    // -----------------------------------------------------------------------
    // The queue-delay case: a PUBLIC initiator reaching a LOCAL target pays a
    // blocking LNA preflight (one extra OPTIONS round trip, deliberately
    // uncached) before the real hop. With a slow permission endpoint the
    // queue phase is the whole hop.
    // -----------------------------------------------------------------------
    let mut lna_client = lna_client();
    let url = Url::parse(&format!("{base}/lna")).expect("url");
    let initiator =
        Origin::from_url(&Url::parse("https://public.example").expect("initiator")).expect("origin");
    let req = Request::get(url).with_fetch_metadata(
        FetchMetadata::new(
            Url::parse(&format!("{base}/lna")).expect("url"),
            FetchDest::Empty,
            FetchMode::NoCors,
        )
        .with_initiator(Some(initiator)),
    );
    lna_client.fetch(req).expect("lna fetch");
    let lna_timings = lna_client.take_request_timings();
    let lna_breakdown = net::wait_breakdown(&lna_timings);
    println!("\nLNA queue-delay case (public initiator → local target)");
    for t in &lna_timings {
        println!(
            "  hop {}: t_queued={:.2}ms (lna preflight {:.2}ms) t_first_byte={:.2}ms t_total={:.2}ms",
            t.url,
            t.t_queued_ms,
            t.lna_preflight_ms,
            t.t_first_byte_ms,
            t.t_total_ms
        );
    }
    println!(
        "  dominant={} queued_dominant_share={:.0}%",
        lna_breakdown.dominant,
        lna_breakdown.queued_dominant_share * 100.0
    );

    drop(client);
    drop(lna_client);
    // Let the fixture's accept loop exit.
    if let Ok(s) = TcpStream::connect_timeout(
        &listener.local_addr().expect("addr"),
        Duration::from_millis(200),
    ) {
        let _ = s.shutdown(Shutdown::Write);
    }
}

/// A client whose private DNS cache classifies `public.example` as PUBLIC
/// (mirroring the integration test's scripted resolver, literals included).
fn lna_client() -> Client {
    struct PublicResolver;
    impl DnsResolver for PublicResolver {
        fn resolve(&self, host: &str, port: u16) -> Result<Vec<DnsRecord>, DnsFailure> {
            if let Ok(ip) = host.parse::<IpAddr>() {
                return Ok(vec![DnsRecord {
                    addr: SocketAddr::new(ip, port),
                    ttl: Duration::from_secs(60),
                }]);
            }
            Ok(vec![DnsRecord {
                addr: "93.184.216.34:443"
                    .parse()
                    .expect("public address parses"),
                ttl: Duration::from_secs(60),
            }])
        }
    }
    let mut client = Client::new(ClientConfig::default()).expect("client");
    client.set_dns_cache(DnsCache::with_resolver(Arc::new(PublicResolver)));
    client
}

fn serve(mut stream: TcpStream) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .ok();
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let Some(req) = read_request(&mut stream, &mut buf) else {
            break;
        };
        let line = req.lines().next().unwrap_or("").to_string();
        let response: Vec<u8> = if line.starts_with("OPTIONS") {
            // The permission endpoint is deliberately slow: this is the
            // queue-delay demo's blocking preflight.
            thread::sleep(LNA_DELAY);
            b"HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Local-Network: true\r\nContent-Length: 0\r\n\r\n".to_vec()
        } else if line.contains("/slow") {
            thread::sleep(SLOW_DELAY);
            response(200, b"slow-ok")
        } else if line.contains("/go") {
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