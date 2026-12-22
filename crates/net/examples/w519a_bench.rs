//! KYVELIX-W519A: before/after benchmark for net internal bottlenecks.
//!
//! Run: cargo run -p net --example w519a_bench
//! Measures: preload scanner time+allocs, H3 request body copy/allocs,
//! batch_reqs clone allocs, shared-h2 fetch_many allocs, and the shared-pool
//! cold-wait wakeup count (1 ms poll vs condvar).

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
use net::h3::h3_request_for;
use net::h3::session::H3Frame;
use net::preload::PreloadScanner;
use net::{Client, ClientConfig, Request, TlsConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use url::Url;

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
    fn start(body: Vec<u8>, delay: Duration) -> Self {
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
                        thread::spawn(move || {
                            if !delay.is_zero() {
                                thread::sleep(delay);
                            }
                            serve_h2(stream, cfg, body);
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

fn ctxt_switches() -> u64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("voluntary_ctxt_switches:") {
            return rest.trim().parse().unwrap_or(0);
        }
    }
    0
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

    // ---- 2. H3 request body copy + frame encode --------------------------
    let body_len = 1024 * 1024;
    let mut req = Request::get(Url::parse("https://example.com/upload").unwrap());
    req.method = "POST".into();
    req.body = vec![0x5au8; body_len];
    let a0 = allocs();
    let l0 = live();
    let h3req = h3_request_for(&req, "example.com", 443);
    let h3_allocs = allocs() - a0;
    let h3_live = live() as isize - l0 as isize;
    println!(
        "H3_BODY h3_request_for body_bytes={} allocs={} live_delta_bytes={}",
        body_len, h3_allocs, h3_live
    );
    let a0 = allocs();
    let l0 = live();
    let h3_body_clone = h3req.body.clone();
    let clone_allocs = allocs() - a0;
    let clone_live = live() as isize - l0 as isize;
    println!(
        "H3_BODY_CLONE body_bytes={} allocs={} live_delta_bytes={}",
        body_len, clone_allocs, clone_live
    );
    drop(h3_body_clone);
    let data = bytes::Bytes::from(vec![0x5au8; body_len]);
    let a0 = allocs();
    let l0 = live();
    let mut frame = Vec::new();
    H3Frame::Data { data, fin: true }.encode(&mut frame);
    let enc_allocs = allocs() - a0;
    let enc_live = live() as isize - l0 as isize;
    println!(
        "H3_FRAME_ENCODE body_bytes={} allocs={} live_delta_bytes={} frame_bytes={}",
        body_len, enc_allocs, enc_live, frame.len()
    );
    let a0 = allocs();
    let l0 = live();
    let mut hdr = Vec::with_capacity(16);
    net::h3::session::encode_data_header(body_len, &mut hdr);
    let hdr_allocs = allocs() - a0;
    let hdr_live = live() as isize - l0 as isize;
    println!(
        "H3_DATA_HEADER body_bytes={} allocs={} live_delta_bytes={} hdr_bytes={}",
        body_len, hdr_allocs, hdr_live, hdr.len()
    );
    drop(hdr);
    drop(h3req);
    drop(frame);

    // ---- 3. batch_reqs clone + fetch_many allocs -------------------------
    let h2 = H2Server::start(b"KYVELIX-W519A-OK".to_vec(), Duration::ZERO);
    let url = h2.url("/bench");
    let cfg = ClientConfig {
        tls: TlsConfig {
            identity: "w519a-bench".to_string(),
            danger_accept_invalid_certs: true,
            ..TlsConfig::default()
        },
        h3_enabled: false,
        ..ClientConfig::default()
    };
    let mut client = Client::new(cfg).expect("client");
    let reqs: Vec<Request> = (0..8).map(|_| Request::get(url.clone())).collect();
    let a0 = allocs();
    let l0 = live();
    let cloned = reqs.clone();
    let clone_allocs = allocs() - a0;
    let clone_live = live() as isize - l0 as isize;
    println!(
        "BATCH_CLONE n={} allocs={} live_delta_bytes={}",
        reqs.len(),
        clone_allocs,
        clone_live
    );
    drop(cloned);
    // Warm the shared h2 driver.
    let _ = client.fetch_many(&reqs);
    let a0 = allocs();
    let n = 10usize;
    for _ in 0..n {
        let rs = client.fetch_many(&reqs);
        assert!(rs.iter().all(|r| matches!(r, Ok(x) if x.status == 200)));
    }
    println!(
        "FETCH_MANY n={} batch={} allocs_per_batch={}",
        n,
        reqs.len(),
        (allocs() - a0) / n
    );

    // ---- 4. Shared-pool cold-wait wakeups (1 ms poll vs condvar) ---------
    let slow = H2Server::start(b"slow".to_vec(), Duration::from_millis(250));
    let slow_url = slow.url("/slow");
    let identity = "w519a-wait";
    let mk = || {
        let cfg = ClientConfig {
            tls: TlsConfig {
                identity: identity.to_string(),
                danger_accept_invalid_certs: true,
                ..TlsConfig::default()
            },
            h3_enabled: false,
            ..ClientConfig::default()
        };
        Client::new(cfg).expect("client")
    };
    let mut c1 = mk();
    let mut c2 = mk();
    let u1 = slow_url.clone();
    let u2 = slow_url.clone();
    let t1 = thread::spawn(move || {
        let _ = c1.fetch_once(&Request::get(u1));
    });
    thread::sleep(Duration::from_millis(30));
    let sw0 = ctxt_switches();
    let t0 = Instant::now();
    let _ = c2.fetch_once(&Request::get(u2));
    let wait_ms = t0.elapsed().as_secs_f64() * 1e3;
    let sw1 = ctxt_switches();
    let _ = t1.join();
    println!(
        "COLD_WAIT wait_ms={:.1} ctxt_switches_delta={}",
        wait_ms,
        sw1.saturating_sub(sw0)
    );
}
