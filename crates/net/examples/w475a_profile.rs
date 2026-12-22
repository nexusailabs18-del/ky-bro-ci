//! KYVELIX-W475A: net memory + startup profiler (crates/net only).
//!
//! Run: cargo run --release -p net --example w475a_profile
//! Measures live allocator bytes (counting global allocator), struct sizes,
//! static-init cost, Client::new cost, per-connection retained buffers after
//! loopback h1/h2 fetches, decoded-body capacity, DNS/Alt-Svc caches, prewarm
//! threads, and a 20-client soak.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use net::h2::frames::{
    Frame, FrameHeader, FramePayload, FrameType, Setting, SettingId, flags,
};
use net::h2::hpack::Encoder;
use net::{
    Client, ClientConfig, DnsCache, DnsConfig, DnsRecord, DnsResolver, DnsFailure, Request,
    TlsConfig, TlsConnector,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use url::Url;

// ---------------------------------------------------------------------------
// Counting allocator
// ---------------------------------------------------------------------------
struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = System.alloc(layout);
        if !p.is_null() {
            let n = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            let mut peak = PEAK.load(Ordering::Relaxed);
            while n > peak {
                match PEAK.compare_exchange_weak(peak, n, Ordering::Relaxed, Ordering::Relaxed) {
                    Ok(_) => break,
                    Err(cur) => peak = cur,
                }
            }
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
                let d = new_size - layout.size();
                let n = LIVE.fetch_add(d, Ordering::Relaxed) + d;
                let mut peak = PEAK.load(Ordering::Relaxed);
                while n > peak {
                    match PEAK.compare_exchange_weak(peak, n, Ordering::Relaxed, Ordering::Relaxed) {
                        Ok(_) => break,
                        Err(cur) => peak = cur,
                    }
                }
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
    let pages: usize = s.split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or(0);
    pages * 4
}
fn threads() -> usize {
    std::fs::read_dir("/proc/self/task").map(|d| d.count()).unwrap_or(0)
}

struct Delta {
    bytes: isize,
    allocs: usize,
    us: f64,
}
fn measure<T>(f: impl FnOnce() -> T) -> (T, Delta) {
    let b = live();
    let a = allocs();
    let t = Instant::now();
    let out = f();
    let us = t.elapsed().as_secs_f64() * 1e6;
    (
        out,
        Delta {
            bytes: live() as isize - b as isize,
            allocs: allocs() - a,
            us,
        },
    )
}

// ---------------------------------------------------------------------------
// Loopback HTTP/1.1 server (plain)
// ---------------------------------------------------------------------------
struct H1Server {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}
impl H1Server {
    fn start(body: Vec<u8>, gzip: bool) -> Self {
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
                            s.set_read_timeout(Some(Duration::from_secs(2))).ok();
                            let mut buf = Vec::new();
                            let mut chunk = [0u8; 4096];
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
                            let head = if gzip {
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
                                    body.len()
                                )
                            } else {
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n",
                                    body.len()
                                )
                            };
                            if s.write_all(head.as_bytes()).is_err() {
                                return;
                            }
                            if s.write_all(&body).is_err() {
                                return;
                            }
                            let _ = s.flush();
                            // keep-alive: wait for next request until peer closes
                            loop {
                                let mut b2 = Vec::new();
                                loop {
                                    let n = match s.read(&mut chunk) {
                                        Ok(0) | Err(_) => return,
                                        Ok(n) => n,
                                    };
                                    b2.extend_from_slice(&chunk[..n]);
                                    if b2.windows(4).any(|w| w == b"\r\n\r\n") {
                                        break;
                                    }
                                }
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
        Self { addr, stop, handle: Some(handle) }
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
        Self { addr, stop, handle: Some(handle) }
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
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok();
    let conn = match ServerConnection::new(cfg) {
        Ok(c) => c,
        Err(_) => return,
    };
    let mut tls = StreamOwned::new(conn, stream);
    let settings = Frame {
        header: FrameHeader { length: 0, frame_type: FrameType::Settings, flags: 0, stream_id: 0 },
        payload: FramePayload::Settings {
            settings: vec![
                Setting { id: SettingId::InitialWindowSize, value: 65_535 },
                Setting { id: SettingId::MaxFrameSize, value: 16_384 },
                Setting { id: SettingId::MaxConcurrentStreams, value: 250 },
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
                    payload: FramePayload::Settings { settings: Vec::new(), ack: true },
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
                h.write_to(&mut tls).ok();
                // send body in 16KiB DATA frames
                let mut off = 0usize;
                while off < body.len() {
                    let end = (off + 16384).min(body.len());
                    let last = end == body.len();
                    let d = Frame {
                        header: FrameHeader {
                            length: 0,
                            frame_type: FrameType::Data,
                            flags: 0,
                            stream_id: sid,
                        },
                        payload: FramePayload::Data {
                            data: body[off..end].to_vec(),
                            padded: false,
                            end_stream: last,
                        },
                    };
                    d.write_to(&mut tls).ok();
                    off = end;
                }
                tls.flush().ok();
            }
            FramePayload::Ping { ack: false, opaque_data } => {
                let ack = Frame {
                    header: FrameHeader {
                        length: 0,
                        frame_type: FrameType::Ping,
                        flags: flags::PING_ACK,
                        stream_id: 0,
                    },
                    payload: FramePayload::Ping { opaque_data: *opaque_data, ack: true },
                };
                ack.write_to(&mut tls).ok();
                tls.flush().ok();
            }
            FramePayload::GoAway { .. } => break,
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Scripted DNS resolver
// ---------------------------------------------------------------------------
struct ScriptedDns;
impl DnsResolver for ScriptedDns {
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<DnsRecord>, DnsFailure> {
        Ok(vec![DnsRecord {
            addr: format!("127.0.0.1:{port}").parse().unwrap(),
            ttl: Duration::from_secs(60),
        }])
        .map(|v| {
            let _ = host;
            v
        })
    }
}

fn main() {
    let hn = std::fs::read("/tmp/opencode/w400a-hn.html").unwrap_or_else(|_| vec![b'x'; 32432]);
    let big = std::fs::read("/tmp/opencode/w400a-1mb.html").unwrap_or_else(|_| vec![b'y'; 1015704]);
    let gz = {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(&hn).unwrap();
        e.finish().unwrap()
    };

    println!("== sizes ==");
    println!("RequestTiming={} HopTiming={} Response={} Request={} Headers={} EarlyHint={}",
        std::mem::size_of::<net::RequestTiming>(),
        std::mem::size_of::<net::HopTiming>(),
        std::mem::size_of::<net::h1::Response>(),
        std::mem::size_of::<net::Request>(),
        std::mem::size_of::<net::Headers>(),
        std::mem::size_of::<net::EarlyHint>(),
    );
    println!("TlsConfig={} ClientConfig={} DnsConfig={}",
        std::mem::size_of::<TlsConfig>(),
        std::mem::size_of::<ClientConfig>(),
        std::mem::size_of::<DnsConfig>());

    println!("== static init / constructors ==");
    let (_, d) = measure(|| net::timing::TimingLog::new());
    println!("TimingLog::new: {} B, {} allocs, {:.1} us", d.bytes, d.allocs, d.us);
    let (_, d) = measure(|| TlsConfig::default().build_client_config().unwrap());
    println!("TlsConfig::build_client_config: {} B, {} allocs, {:.1} us", d.bytes, d.allocs, d.us);
    let (_, d) = measure(|| TlsConnector::new(&TlsConfig::default()).unwrap());
    println!("TlsConnector::new: {} B, {} allocs, {:.1} us", d.bytes, d.allocs, d.us);
    let (_, d) = measure(|| {
        let mut e = Encoder::new();
        let _ = e.encode(&[(":method".into(), "GET".into()), ("user-agent".into(), "x".into())]);
    });
    println!("hpack huffman init+encode: {} B, {} allocs, {:.1} us", d.bytes, d.allocs, d.us);
    let (_, d) = measure(|| {
        let u = Url::parse("https://example.com/").unwrap();
        let m = net::fetch_metadata::FetchMetadata::new(
            u,
            net::fetch_metadata::FetchDest::Document,
            net::fetch_metadata::FetchMode::Navigate,
        );
        let _ = m.wire_headers();
    });
    println!("fetch_metadata suffix_index init: {} B, {} allocs, {:.1} us", d.bytes, d.allocs, d.us);

    // Client::new default identity (private pool)
    let (c, d) = measure(|| Client::new(ClientConfig::default()).unwrap());
    println!("Client::new(default): {} B, {} allocs, {:.1} us", d.bytes, d.allocs, d.us);
    drop(c);
    // Client::new named identity (shared pool)
    let mut cfg = ClientConfig::default();
    cfg.tls.identity = "w475a-prof-a".into();
    let (c, d) = measure(|| Client::new(cfg.clone()).unwrap());
    println!("Client::new(named): {} B, {} allocs, {:.1} us", d.bytes, d.allocs, d.us);
    drop(c);
    // 20 clients same named identity (subres pool shape)
    let b = live();
    let t = Instant::now();
    let clients: Vec<Client> = (0..20).map(|_| Client::new(cfg.clone()).unwrap()).collect();
    println!("20x Client::new(named): {} B total ({} B/client), {:.1} us total",
        live() as isize - b as isize, (live() as isize - b as isize) / 20, t.elapsed().as_secs_f64() * 1e6);
    drop(clients);
    // 20 clients default identity
    let b = live();
    let t = Instant::now();
    let clients: Vec<Client> = (0..20).map(|_| Client::new(ClientConfig::default()).unwrap()).collect();
    println!("20x Client::new(default): {} B total ({} B/client), {:.1} us total",
        live() as isize - b as isize, (live() as isize - b as isize) / 20, t.elapsed().as_secs_f64() * 1e6);
    drop(clients);

    // DNS cache
    let (cache, d) = measure(|| {
        let c = DnsCache::new(Arc::new(ScriptedDns), DnsConfig::default());
        for i in 0..100 {
            let _ = c.resolve(&format!("host{i}.example.com"), 443);
        }
        c
    });
    println!("DnsCache 100 entries: {} B ({} B/entry), {:.1} us", d.bytes, d.bytes / 100, d.us);
    drop(cache);

    // Alt-Svc cache
    let (cache, d) = measure(|| {
        let mut c = net::AltSvcCache::new();
        for i in 0..100 {
            c.learn(&format!("host{i}.example.com:443"), "h3=\":443\"; ma=86400");
        }
        c
    });
    println!("AltSvcCache 100 entries: {} B ({} B/entry), {:.1} us", d.bytes, d.bytes / 100, d.us);
    drop(cache);

    // H1 loopback fetch: HN plain
    let srv = H1Server::start(hn.clone(), false);
    let mut cfg = ClientConfig::default();
    cfg.tls.identity = "w475a-prof-h1".into();
    let mut client = Client::new(cfg.clone()).unwrap();
    let req = Request::get(srv.url("/hn"));
    let b = live();
    let resp = client.fetch_once(&req).unwrap();
    let after_fetch = live() as isize - b as isize;
    println!("H1 HN fetch: body len={} cap={} client-retained={} B", resp.body.len(), resp.body.capacity(), after_fetch);
    let b2 = live();
    drop(resp);
    println!("H1 HN after drop resp: {} B released", b2 as isize - live() as isize);
    let b3 = live();
    drop(client);
    println!("H1 HN after drop client: {} B released", b3 as isize - live() as isize);
    drop(srv);

    // H1 loopback fetch: 1MB plain
    let srv = H1Server::start(big.clone(), false);
    let mut cfg = ClientConfig::default();
    cfg.tls.identity = "w475a-prof-h1b".into();
    let mut client = Client::new(cfg.clone()).unwrap();
    let req = Request::get(srv.url("/big"));
    let b = live();
    let resp = client.fetch_once(&req).unwrap();
    let after_fetch = live() as isize - b as isize;
    println!("H1 1MB fetch: body len={} cap={} client-retained={} B", resp.body.len(), resp.body.capacity(), after_fetch);
    drop(resp);
    let b3 = live();
    drop(client);
    println!("H1 1MB after drop client: {} B released", b3 as isize - live() as isize);
    drop(srv);

    // H1 gzip HN fetch (decoded body capacity)
    let srv = H1Server::start(gz.clone(), true);
    let mut cfg = ClientConfig::default();
    cfg.tls.identity = "w475a-prof-h1g".into();
    let mut client = Client::new(cfg.clone()).unwrap();
    let req = Request::get(srv.url("/hn.gz"));
    let resp = client.fetch_once(&req).unwrap();
    println!("H1 HN gzip: wire={} decoded len={} cap={}", gz.len(), resp.body.len(), resp.body.capacity());
    drop(resp);
    drop(client);
    drop(srv);

    // H2 TLS loopback fetch: HN
    let srv = H2Server::start(hn.clone());
    let mut cfg = ClientConfig::default();
    cfg.tls.identity = "w475a-prof-h2".into();
    cfg.tls.danger_accept_invalid_certs = true;
    let mut client = Client::new(cfg.clone()).unwrap();
    let req = Request::get(srv.url("/hn"));
    let th0 = threads();
    let b = live();
    let resp = client.fetch_once(&req).unwrap();
    let after_fetch = live() as isize - b as isize;
    println!("H2 HN fetch: proto_minor={} body len={} cap={} client-retained={} B threads+{}",
        resp.http_minor, resp.body.len(), resp.body.capacity(), after_fetch, threads() - th0);
    drop(resp);
    let b3 = live();
    drop(client);
    println!("H2 HN after drop client: {} B released (shared pool keeps driver)", b3 as isize - live() as isize);
    drop(srv);

    // H2 1MB
    let srv = H2Server::start(big.clone());
    let mut cfg = ClientConfig::default();
    cfg.tls.identity = "w475a-prof-h2b".into();
    cfg.tls.danger_accept_invalid_certs = true;
    let mut client = Client::new(cfg.clone()).unwrap();
    let req = Request::get(srv.url("/big"));
    let b = live();
    let resp = client.fetch_once(&req).unwrap();
    let after_fetch = live() as isize - b as isize;
    println!("H2 1MB fetch: body len={} cap={} client-retained={} B", resp.body.len(), resp.body.capacity(), after_fetch);
    drop(resp);
    drop(client);
    drop(srv);

    // TLS session store after h2 handshakes
    println!("TLS session store entries (approx): live={} B", live());

    // Prewarm thread + registry
    let srv = H2Server::start(hn.clone());
    let mut cfg = ClientConfig::default();
    cfg.tls.identity = "w475a-prof-pre".into();
    cfg.tls.danger_accept_invalid_certs = true;
    let th0 = threads();
    let b = live();
    let h = net::prewarm_with_config(cfg.clone(), &srv.url("/").to_string(), None);
    let r = h.wait_timeout(Duration::from_secs(3));
    println!("prewarm: kind={:?} threads+{} live+{} B", r.map(|x| x.kind), threads() - th0, live() as isize - b as isize);
    drop(h);
    drop(srv);

    // 20-client soak: each fetches HN over h1 loopback
    let srv = H1Server::start(hn.clone(), false);
    let mut cfg = ClientConfig::default();
    cfg.tls.identity = "w475a-prof-soak".into();
    let b = live();
    let rss0 = rss_kb();
    let mut clients: Vec<Client> = (0..20).map(|_| Client::new(cfg.clone()).unwrap()).collect();
    let mut bodies = Vec::new();
    for c in clients.iter_mut() {
        let req = Request::get(srv.url("/hn"));
        let r = c.fetch_once(&req).unwrap();
        bodies.push(r.body);
    }
    println!("20-client soak (HN h1): live+{} B, rss+{} KB, threads={}", live() as isize - b as isize, rss_kb() as isize - rss0 as isize, threads());
    drop(bodies);
    drop(clients);
    drop(srv);

    println!("final live={} B rss={} KB threads={}", live(), rss_kb(), threads());
}
