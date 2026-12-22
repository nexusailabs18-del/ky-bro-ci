//! KYVELIX-W502A: before/after benchmark for net internal bottlenecks.
//!
//! Run: cargo run -p net --example w502a_bench
//! Measures: preload scanner on large HTML (time + allocs), shared-h2 single
//! request latency + allocs/request, H3 trace old-vs-new pattern cost, and
//! per-identity scope-map memory after creating 2000 DNS scopes.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use net::h2::frames::{
    Frame, FrameHeader, FramePayload, FrameType, Setting, SettingId, flags,
};
use net::h2::hpack::Encoder;
use net::preload::PreloadScanner;
use net::{Client, ClientConfig, Request, TlsConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use url::Url;

// ---------------------------------------------------------------------------
// Counting allocator
// ---------------------------------------------------------------------------
struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = System.alloc(layout);
        if !p.is_null() {
            LIVE.fetch_add(layout.size(), Ordering::Relaxed);
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        System.dealloc(ptr, layout);
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = System.realloc(ptr, layout, new_size);
        if !p.is_null() {
            if new_size >= layout.size() {
                LIVE.fetch_add(new_size - layout.size(), Ordering::Relaxed);
            } else {
                LIVE.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        p
    }
}

#[global_allocator]
static A: Counting = Counting;

fn live() -> usize {
    LIVE.load(Ordering::Relaxed)
}
fn allocs() -> usize {
    ALLOCS.load(Ordering::Relaxed)
}
fn rss_kb() -> usize {
    let s = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages: usize = s
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    pages * 4
}

// ---------------------------------------------------------------------------
// Loopback HTTP/1.1 server (plain, keep-alive)
// ---------------------------------------------------------------------------
struct H1Server {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}
impl H1Server {
    fn start(body: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let body = body.clone();
                        thread::spawn(move || {
                            s.set_nodelay(true).ok();
                            s.set_read_timeout(Some(Duration::from_secs(2))).ok();
                            let mut chunk = [0u8; 4096];
                            let mut buf = Vec::new();
                            loop {
                                buf.clear();
                                loop {
                                    let n = match s.read(&mut chunk) {
                                        Ok(0) | Err(_) => return,
                                        Ok(n) => n,
                                    };
                                    buf.extend_from_slice(&chunk[..n]);
                                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                        break;
                                    }
                                }
                                let head = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n",
                                    body.len()
                                );
                                if s.write_all(head.as_bytes()).is_err()
                                    || s.write_all(&body).is_err()
                                {
                                    return;
                                }
                                let _ = s.flush();
                            }
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }
    fn url(&self, path: &str) -> Url {
        Url::parse(&format!("http://{}{}", self.addr, path)).unwrap()
    }
}
impl Drop for H1Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Loopback HTTP/2 TLS server
// ---------------------------------------------------------------------------
const CERT_PEM: &str = include_str!("ja3_prototype_cert.pem");
const KEY_PEM: &str = include_str!("ja3_prototype_key.pem");

fn server_config() -> ServerConfig {
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut CERT_PEM.as_bytes())
        .expect("parse certificates")
        .into_iter()
        .map(CertificateDer::from)
        .collect();
    let key_der = rustls_pemfile::pkcs8_private_keys(&mut KEY_PEM.as_bytes())
        .expect("parse private keys")
        .into_iter()
        .next()
        .expect("private key present");
    let key: PrivateKeyDer<'static> = PrivateKeyDer::Pkcs8(key_der.into());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("server config");
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    cfg
}

struct H2Server {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}
impl H2Server {
    fn start(body: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        let cfg = Arc::new(server_config());
        let handle = thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let cfg = Arc::clone(&cfg);
                        let body = body.clone();
                        thread::spawn(move || serve_h2(stream, cfg, body));
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }
    fn url(&self, path: &str) -> Url {
        Url::parse(&format!("https://{}{}", self.addr, path)).unwrap()
    }
}
impl Drop for H2Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve_h2(stream: TcpStream, cfg: Arc<ServerConfig>, body: Vec<u8>) {
    stream.set_nodelay(true).ok();
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok();
    let conn = match ServerConnection::new(cfg) {
        Ok(c) => c,
        Err(_) => return,
    };
    let mut tls = StreamOwned::new(conn, stream);
    let settings = Frame {
        header: FrameHeader {
            length: 0,
            frame_type: FrameType::Settings,
            flags: 0,
            stream_id: 0,
        },
        payload: FramePayload::Settings {
            settings: vec![
                Setting {
                    id: SettingId::InitialWindowSize,
                    value: 65_535,
                },
                Setting {
                    id: SettingId::MaxFrameSize,
                    value: 16_384,
                },
                Setting {
                    id: SettingId::MaxConcurrentStreams,
                    value: 250,
                },
            ],
            ack: false,
        },
    };
    if settings.write_to(&mut tls).is_err() || tls.flush().is_err() {
        return;
    }
    let mut preface = [0u8; 24];
    if tls.read_exact(&mut preface).is_err() {
        return;
    }
    let mut encoder = Encoder::new();
    loop {
        let frame = match Frame::decode(&mut tls) {
            Ok(f) => f,
            Err(_) => break,
        };
        match &frame.payload {
            FramePayload::Settings { ack: false, .. } => {
                let ack = Frame {
                    header: FrameHeader {
                        length: 0,
                        frame_type: FrameType::Settings,
                        flags: flags::SETTINGS_ACK,
                        stream_id: 0,
                    },
                    payload: FramePayload::Settings {
                        settings: Vec::new(),
                        ack: true,
                    },
                };
                ack.write_to(&mut tls).ok();
                tls.flush().ok();
            }
            FramePayload::Headers { .. } => {
                let sid = frame.header.stream_id;
                let hdrs = vec![
                    (":status".to_string(), "200".to_string()),
                    ("content-type".to_string(), "text/html".to_string()),
                    ("content-length".to_string(), body.len().to_string()),
                ];
                let block = encoder.encode(&hdrs);
                let h = Frame {
                    header: FrameHeader {
                        length: 0,
                        frame_type: FrameType::Headers,
                        flags: 0,
                        stream_id: sid,
                    },
                    payload: FramePayload::Headers {
                        header_block: block,
                        end_stream: false,
                        end_headers: true,
                        padded: false,
                        priority: None,
                    },
                };
                let d = Frame {
                    header: FrameHeader {
                        length: 0,
                        frame_type: FrameType::Data,
                        flags: 0,
                        stream_id: sid,
                    },
                    payload: FramePayload::Data {
                        data: body.clone(),
                        padded: false,
                        end_stream: true,
                    },
                };
                if h.write_to(&mut tls).is_err() || d.write_to(&mut tls).is_err() {
                    break;
                }
                let _ = tls.flush();
            }
            FramePayload::GoAway { .. } => break,
            _ => {}
        }
    }
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn main() {
    // ---- 1. Preload scanner on large HTML --------------------------------
    let mut html = String::new();
    html.push_str("<html><head>");
    for i in 0..100 {
        html.push_str(&format!(
            "<link rel=\"preconnect\" href=\"https://pre{}.example.com/\">",
            i % 20
        ));
    }
    html.push_str("</head><body>");
    for i in 0..1200 {
        html.push_str(&format!(
            "<script src=\"https://cdn{}.example.com/assets/app-{}.js\"></script>",
            i % 20,
            i
        ));
        if i % 4 == 0 {
            html.push_str(&format!(
                "<img src=\"https://cdn{}.example.com/assets/app-{}.js\">",
                i % 20,
                i
            ));
        }
    }
    html.push_str("</body></html>");
    let base = Url::parse("https://example.com/").unwrap();
    let mut times = Vec::new();
    let mut last = (0usize, 0usize, 0usize);
    let mut scan_allocs = 0usize;
    for _ in 0..5 {
        let a0 = allocs();
        let t0 = Instant::now();
        let mut sc = PreloadScanner::new(&base, &[]);
        for chunk in html.as_bytes().chunks(8192) {
            let _ = sc.feed(chunk);
        }
        let _ = sc.finish();
        let us = t0.elapsed().as_secs_f64() * 1e6;
        scan_allocs = allocs() - a0;
        last = (sc.discovered().len(), sc.repeats(), sc.resyncs());
        times.push(us);
    }
    println!(
        "PRELOAD html_bytes={} discovered={} repeats={} resyncs={} median_us={:.1} allocs={}",
        html.len(),
        last.0,
        last.1,
        last.2,
        median(times),
        scan_allocs
    );
    let t0 = Instant::now();
    let hints = net::scan_origin_hints(&base, &html);
    println!(
        "SCAN_ORIGIN_HINTS hints={} us={:.1}",
        hints.len(),
        t0.elapsed().as_secs_f64() * 1e6
    );

    // ---- 2. Shared-h2 single-request latency + allocs --------------------
    let h2 = H2Server::start(b"KYVELIX-W502A-OK".to_vec());
    let url = h2.url("/bench");
    let cfg = ClientConfig {
        tls: TlsConfig {
            identity: "w502a-bench".to_string(),
            danger_accept_invalid_certs: true,
            ..TlsConfig::default()
        },
        h3_enabled: false,
        ..ClientConfig::default()
    };
    let mut client = Client::new(cfg).expect("client");
    for _ in 0..2 {
        let _ = client.fetch_once(&Request::get(url.clone())).expect("warm");
    }
    let mut lat = Vec::new();
    let a0 = allocs();
    let n = 30usize;
    for _ in 0..n {
        let t0 = Instant::now();
        let r = client.fetch_once(&Request::get(url.clone())).expect("fetch");
        assert_eq!(r.status, 200);
        lat.push(t0.elapsed().as_secs_f64() * 1e6);
    }
    let per_req_allocs = (allocs() - a0) / n;
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p95 = lat[(lat.len() * 95 / 100).min(lat.len() - 1)];
    println!(
        "SHARED_H2 single_req n={} median_us={:.1} p95_us={:.1} allocs_per_req={}",
        n,
        median(lat.clone()),
        p95,
        per_req_allocs
    );
    if let Some(h) = client.take_request_timings().last() {
        println!(
            "HOP pooled={} queued={:.2} dns={:.2} tcp={:.2} tls={:.2} first_byte={:.2} headers={:.2} transfer={:.2} post={:.2} total={:.2}",
            h.pooled, h.t_queued_ms, h.t_dns_ms, h.t_tcp_ms, h.t_tls_ms, h.t_first_byte_ms, h.t_headers_ms, h.t_transfer_ms, h.t_post_ms, h.t_total_ms
        );
    }

    // ---- 3. H1 fetch allocs (request prep clones) ------------------------
    let h1 = H1Server::start(b"ok".to_vec());
    let h1url = h1.url("/bench");
    let cfg1 = ClientConfig {
        tls: TlsConfig {
            identity: "w502a-h1".to_string(),
            danger_accept_invalid_certs: true,
            ..TlsConfig::default()
        },
        h3_enabled: false,
        ..ClientConfig::default()
    };
    let mut c1 = Client::new(cfg1).expect("client");
    let _ = c1.fetch_once(&Request::get(h1url.clone())).expect("warm");
    let a0 = allocs();
    let n1 = 50usize;
    for _ in 0..n1 {
        let r = c1.fetch_once(&Request::get(h1url.clone())).expect("fetch");
        assert_eq!(r.status, 200);
    }
    println!(
        "H1_FETCH n={} allocs_per_req={}",
        n1,
        (allocs() - a0) / n1
    );

    // ---- 4. H3 trace old-vs-new pattern cost -----------------------------
    let iters = 200_000usize;
    let t0 = Instant::now();
    let mut acc = 0usize;
    for i in 0..iters {
        if std::env::var_os("KYVELIX_H3_TRACE").is_some() {
            acc += format!("request done ok={}", i % 2 == 0).len();
        }
    }
    let old_ns = t0.elapsed().as_secs_f64() * 1e9 / iters as f64;
    static TRACE: OnceLock<bool> = OnceLock::new();
    let t0 = Instant::now();
    for i in 0..iters {
        if *TRACE.get_or_init(|| std::env::var_os("KYVELIX_H3_TRACE").is_some()) {
            acc += format!("request done ok={}", i % 2 == 0).len();
        }
    }
    let new_ns = t0.elapsed().as_secs_f64() * 1e9 / iters as f64;
    println!(
        "H3_TRACE old_env_plus_format_ns={:.1} new_static_bool_ns={:.1} acc={}",
        old_ns, new_ns, acc
    );

    // ---- 5. Scope-map memory after 2000 identities -----------------------
    let b_live = live();
    let b_rss = rss_kb();
    let t0 = Instant::now();
    for i in 0..2000 {
        let _ = net::dns::for_scope("w502a-profile", &format!("id-{i}"));
    }
    let scope_us = t0.elapsed().as_secs_f64() * 1e6;
    let d_live = live() as isize - b_live as isize;
    let d_rss = rss_kb() as isize - b_rss as isize;
    println!(
        "SCOPE_MAP dns_scopes=2000 live_delta_bytes={} rss_delta_kb={} us={:.1}",
        d_live, d_rss, scope_us
    );
}
