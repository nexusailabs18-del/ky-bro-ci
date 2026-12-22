//! KYVELIX-W378A: document-loading latency — phase attribution and the
//! streaming (gzip/br/zstd) preload-scanner path.
//!
//! Two loopback fixtures:
//!
//!  1. a phase-split server whose `/slowhead` trickles the response head and
//!     whose `/slowbody` trickles the body, with a redirect route and a
//!     scripted DNS resolver that sleeps once (so `t_dns` is measurable);
//!  2. a document server that writes an encoded HTML body in slow chunks, so
//!     `fetch_streaming` + `PreloadScanner` can prove subresources are
//!     discovered MID-DOWNLOAD rather than only after the body completes.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use net::dns::{DnsCache, DnsFailure, DnsRecord, DnsResolver};
use net::preload::PreloadScanner;
use net::{Client, ClientConfig, Request};
use url::Url;

const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Scripted resolver: `slow.example` takes 30 ms the first time and resolves
/// to loopback; everything else resolves immediately.
struct SlowOnceResolver;
impl DnsResolver for SlowOnceResolver {
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<DnsRecord>, DnsFailure> {
        if let Ok(ip) = host.parse::<std::net::IpAddr>() {
            return Ok(vec![DnsRecord {
                addr: SocketAddr::new(ip, port),
                ttl: Duration::from_secs(60),
            }]);
        }
        thread::sleep(Duration::from_millis(30));
        Ok(vec![DnsRecord {
            addr: SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), port),
            ttl: Duration::from_secs(60),
        }])
    }
}

fn bind() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
    let port = listener.local_addr().expect("addr").port();
    (listener, port)
}

fn read_request(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Option<String> {
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = find(buf, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_string();
            let cl = head
                .lines()
                .find_map(|l| {
                    let (n, v) = l.split_once(':')?;
                    n.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let total = end + 4 + cl;
            while buf.len() < total {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => return None,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
            let full = String::from_utf8_lossy(&buf[..total]).to_string();
            buf.drain(..total);
            return Some(full);
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Phase-split fixture: every response keeps the connection alive.
fn phase_server(listener: TcpListener) {
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || {
                let mut stream = stream;
                stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
                let mut buf = Vec::new();
                while let Some(req) = read_request(&mut stream, &mut buf) {
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    let ok = match path.as_str() {
                        "/redir" => stream
                            .write_all(b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\n\r\n")
                            .is_ok(),
                        "/slowhead" => {
                            // First byte + partial head now, the rest 60 ms later:
                            // t_headers must absorb that wait, t_first_byte must not.
                            let mut ok = stream
                                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n")
                                .is_ok();
                            thread::sleep(Duration::from_millis(60));
                            ok &= stream
                                .write_all(b"Content-Length: 2\r\n\r\nok")
                                .is_ok();
                            ok
                        }
                        "/slowbody" => {
                            let mut ok = stream
                                .write_all(
                                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 8\r\n\r\n",
                                )
                                .is_ok();
                            ok &= stream.write_all(b"slow").is_ok();
                            thread::sleep(Duration::from_millis(60));
                            ok &= stream.write_all(b"-bod").is_ok();
                            ok
                        }
                        _ => stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                            .is_ok(),
                    };
                    if !ok {
                        break;
                    }
                }
            });
        }
    });
}

/// ~48 KiB of low-compressibility text so the encoded body spans several
/// 6 KiB wire chunks.
fn document() -> String {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut noise = String::with_capacity(48 * 1024);
    while noise.len() < 48 * 1024 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        noise.push((b'a' + (x % 26) as u8) as char);
    }
    format!(
        "<html><head><link rel=\"stylesheet\" href=\"/a.css\"><script src=\"/b.js\"></script></head><body><p>{noise}</p></body></html>"
    )
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    let mut e = GzEncoder::new(Vec::new(), Compression::default());
    e.write_all(bytes).unwrap();
    e.finish().unwrap()
}

fn brotli(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut w = brotli::CompressorWriter::new(&mut out, 4096, 5, 22);
        w.write_all(bytes).unwrap();
    }
    out
}

fn zstd(bytes: &[u8]) -> Vec<u8> {
    // Independent frames per 8 KiB so the wire body is genuinely chunk-
    // decodable: one frame for the whole document would sit inside a single
    // 128 KiB zstd block and only decode once that block is complete.
    let mut out = Vec::new();
    for chunk in bytes.chunks(8 * 1024) {
        out.extend(zstd::stream::encode_all(chunk, 3).unwrap());
    }
    out
}

/// Serve the encoded document slowly: headers, then the body in 6 KiB chunks
/// 30 ms apart (total ≈ 240 ms).
fn document_server(listener: TcpListener) {
    let doc = document();
    let gz = gzip(doc.as_bytes());
    let br = brotli(doc.as_bytes());
    let zs = zstd(doc.as_bytes());
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (doc, gz, br, zs) = (doc.clone(), gz.clone(), br.clone(), zs.clone());
            thread::spawn(move || {
                let mut stream = stream;
                stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
                let mut buf = Vec::new();
                let Some(req) = read_request(&mut stream, &mut buf) else {
                    return;
                };
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (coding, body): (&str, &[u8]) = match path {
                    "/doc.gz" => ("gzip", &gz),
                    "/doc.br" => ("br", &br),
                    "/doc.zstd" => ("zstd", &zs),
                    _ => ("identity", doc.as_bytes()),
                };
                let enc = if coding == "identity" {
                    String::new()
                } else {
                    format!("Content-Encoding: {coding}\r\n")
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n{enc}Content-Length: {}\r\n\r\n",
                    body.len()
                );
                if stream.write_all(head.as_bytes()).is_err() {
                    return;
                }
                for chunk in body.chunks(6 * 1024) {
                    if stream.write_all(chunk).is_err() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(30));
                }
            });
        }
    });
}

fn client_with_slow_dns() -> Client {
    let mut client = Client::new(ClientConfig::default()).expect("client");
    client.set_dns_cache(DnsCache::with_resolver(Arc::new(SlowOnceResolver)));
    client
}

#[test]
fn w378a_phase_split_covers_dns_tcp_headers_transfer_redirect_reuse() {
    let (listener, port) = bind();
    phase_server(listener);
    let mut client = client_with_slow_dns();
    let url = |p: &str| Url::parse(&format!("http://slow.example:{port}{p}")).expect("url");

    // Fresh hop: scripted 30 ms DNS + a 60 ms head wait.
    let base = client
        .fetch_once(&Request::get(url("/slowhead")))
        .expect("slowhead");
    assert_eq!(base.status, 200);
    let t = client.take_request_timings().pop().expect("timing");
    assert!(!t.pooled, "fresh hop opened its own socket");
    assert!(t.t_dns_ms >= 20.0, "DNS phase missing: {t:?}");
    assert!(t.t_connect_ms >= t.t_dns_ms, "connect includes DNS: {t:?}");
    assert!(t.t_headers_ms >= 40.0, "head wait must be t_headers: {t:?}");
    assert!(t.t_first_byte_ms < 40.0, "head wait must not be TTFB: {t:?}");

    // Fresh hop: body trickle lands in t_transfer, not t_first_byte.
    let body = client
        .fetch_once(&Request::get(url("/slowbody")))
        .expect("slowbody");
    assert_eq!(body.body, b"slow-bod");
    let t = client.take_request_timings().pop().expect("timing");
    assert!(t.t_transfer_ms >= 40.0, "body wait must be t_transfer: {t:?}");
    assert!(t.t_first_byte_ms < 40.0, "body wait must not be TTFB: {t:?}");
    assert!(t.t_dns_ms < 5.0, "DNS cache hit after first resolve: {t:?}");

    // Redirect chain: per-hop records carry the chain index and the flag.
    let (final_resp, chain) = client.fetch(Request::get(url("/redir"))).expect("redirect");
    assert_eq!(final_resp.status, 200);
    assert_eq!(chain.len(), 1);
    let hops = client.take_request_timings();
    assert_eq!(hops.len(), 2, "one record per redirect hop");
    assert_eq!(hops[0].redirect_index, 0);
    assert!(hops[0].redirected, "3xx + Location is a redirect hop");
    assert_eq!(hops[0].status, 302);
    assert_eq!(hops[1].redirect_index, 1);
    assert!(!hops[1].redirected);
    let b = net::wait_breakdown(&hops);
    assert_eq!(b.redirect_hops, 1);

    // Connection reuse is visible as a pooled hop with zero setup phases.
    client
        .fetch_once(&Request::get(url("/final")))
        .expect("pooled 1");
    client
        .fetch_once(&Request::get(url("/final")))
        .expect("pooled 2");
    let hops = client.take_request_timings();
    let reused = hops.last().expect("pooled timing");
    assert!(reused.pooled, "keep-alive reuse must be reported");
    assert_eq!(reused.t_connect_ms, 0.0);
    assert_eq!(reused.t_dns_ms, 0.0);
}

#[test]
fn w378a_encoded_documents_discover_subresources_mid_download() {
    let (listener, port) = bind();
    document_server(listener);

    for route in ["/doc", "/doc.gz", "/doc.br", "/doc.zstd"] {
        let url = Url::parse(&format!("http://127.0.0.1:{port}{route}")).expect("url");
        let mut client = Client::new(ClientConfig::default()).expect("client");
        let start = Instant::now();
        let mut scanner = PreloadScanner::new(&url, &[]);
        let mut first_css = None;
        let mut sink = |chunk: &[u8]| {
            for found in scanner.feed(chunk) {
                if first_css.is_none() && found.url.path() == "/a.css" {
                    first_css = Some(start.elapsed());
                }
            }
        };
        let resp = client
            .fetch_streaming(Request::get(url.clone()), &mut sink)
            .expect("streaming fetch");
        let total = start.elapsed();
        let first_css = first_css.unwrap_or_else(|| panic!("{route}: no discovery"));
        assert_eq!(resp.status, 200);
        assert!(
            resp.body.starts_with(b"<html>"),
            "{route}: buffered body must still be decoded"
        );
        // The fixture trickles the body over ~240 ms. A correct streaming
        // decode sees the head's <link> in the first chunks; the old
        // "decode only at finish" behaviour could not beat the body.
        assert!(
            first_css + Duration::from_millis(60) < total,
            "{route}: discovery {first_css:?} was not mid-download (total {total:?})"
        );
        // BEFORE (buffered): the same response fetched whole, scanned only
        // afterwards — the pre-W362A behaviour, where discovery cannot come
        // before the body completes. AFTER (streaming) is `first_css` above.
        let mut buffered_client = Client::new(ClientConfig::default()).expect("client");
        let buffered_start = Instant::now();
        let buffered = buffered_client
            .fetch_once(&Request::get(url.clone()))
            .expect("buffered fetch");
        let text = String::from_utf8_lossy(&buffered.body);
        let found = net::hn_timeline::discover_subresources(&text, &url);
        assert!(found.iter().any(|r| r.url.path() == "/a.css"));
        let before = buffered_start.elapsed();
        println!(
            "W378A {route:10} before(buffered) {before:>7.1?}  after(streaming) {first_css:>7.1?}  body {total:>7.1?}"
        );
        assert!(
            first_css < before,
            "{route}: streaming must beat the buffered scan"
        );
    }
}