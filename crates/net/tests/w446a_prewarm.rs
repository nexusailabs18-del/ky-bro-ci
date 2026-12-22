//! KYVELIX-W446A: navigation-origin prewarm — loopback TLS fixture proofs.
//!
//! Coverage:
//!  1. h2 prewarm: TCP+TLS+client preface (SETTINGS) is sent with NO request
//!     before navigation (no HEADERS/cookies); the navigation's Client reuses
//!     the same socket (1 accept, pooled hop, 0 connect/TLS in the nav hop).
//!  2. h1 prewarm: zero application bytes before navigation; nav reuses it.
//!  3. double prewarm (concurrent + after drop): one handshake only.
//!  4. cancellation (pending + pooled-unused): resolves Cancelled promptly,
//!     never pools/keeps an unused socket.
//!  5. bounded idle close: unused prewarmed socket is reaped (env-scaled).
//!  6. strict identity isolation: identity B never sees identity A's socket.
//!  7. kill switch KYVELIX_NET_PREWARM=0: Disabled, no socket opened.
//!  8. Alt-Svc H3 check: live h3 advertisement skips TCP prewarm.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use net::h2::frames::{
    Frame, FrameHeader, FramePayload, FrameType, Setting, SettingId, flags,
};
use net::h2::hpack::Encoder;
use net::tls::session::{cache_key_for, session_store};
use net::{
    prewarm_with_config, Client, ClientConfig, PrewarmKind, PrewarmScope, Request, TlsConfig,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use url::Url;

const CERT_PEM: &str = include_str!("../examples/ja3_prototype_cert.pem");
const KEY_PEM: &str = include_str!("../examples/ja3_prototype_key.pem");
const RESPONSE_BODY: &[u8] = b"KYVELIX-W446A-PREWARM-OK";
const IO_TIMEOUT: Duration = Duration::from_millis(500);

struct EnvGuard {
    key: &'static str,
    old: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let old = std::env::var(key).ok();
        std::env::set_var(key, value);
        net::reset_env_config_for_tests();
        Self { key, old }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.old {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
        net::reset_env_config_for_tests();
    }
}

fn server_config(alpn: &[&[u8]]) -> ServerConfig {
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
    cfg.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    cfg
}

fn cfg(identity: &str) -> ClientConfig {
    ClientConfig {
        tls: TlsConfig {
            danger_accept_invalid_certs: true,
            identity: identity.to_string(),
            ..TlsConfig::default()
        },
        ..ClientConfig::default()
    }
}

// ---------------------------------------------------------------------------
// HTTP/2 fixture (TLS + h2)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct H2Cap {
    conns: usize,
    requests: usize,
    preface: Vec<u8>,
    settings_frames: usize,
    settings_acks: usize,
    window_updates: usize,
    stream_ids: Vec<u32>,
}

struct H2Server {
    url: Url,
    port: u16,
    cap: Arc<Mutex<H2Cap>>,
    stop: Arc<AtomicBool>,
    accept: JoinHandle<()>,
}

impl H2Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind h2 fixture");
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        let cap = Arc::new(Mutex::new(H2Cap::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let cap2 = Arc::clone(&cap);
        let stop2 = Arc::clone(&stop);
        let accept = thread::spawn(move || {
            listener.set_nonblocking(true).ok();
            let cfg = Arc::new(server_config(&[b"h2", b"http/1.1"]));
            while !stop2.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).ok();
                        stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
                        stream.set_nodelay(true).ok();
                        cap2.lock().unwrap().conns += 1;
                        let cfg = Arc::clone(&cfg);
                        let cap = Arc::clone(&cap2);
                        thread::spawn(move || serve_h2_conn(stream, cfg, cap));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: Url::parse(&format!("https://127.0.0.1:{port}/")).unwrap(),
            port,
            cap,
            stop,
            accept,
        }
    }

    fn shutdown(self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.accept.join();
    }
}

fn serve_h2_conn(stream: TcpStream, cfg: Arc<ServerConfig>, cap: Arc<Mutex<H2Cap>>) {
    let conn = match ServerConnection::new(cfg) {
        Ok(c) => c,
        Err(_) => return,
    };
    let mut tls = StreamOwned::new(conn, stream);
    // Server preface SETTINGS first (RFC 9113 §3.4).
    let settings = Frame {
        header: FrameHeader {
            length: 0,
            frame_type: FrameType::Settings,
            flags: 0,
            stream_id: 0,
        },
        payload: FramePayload::Settings {
            settings: vec![
                Setting { id: SettingId::InitialWindowSize, value: 65_535 },
                Setting { id: SettingId::MaxFrameSize, value: 16_384 },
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
    cap.lock().unwrap().preface = preface.to_vec();
    let mut encoder = Encoder::new();
    loop {
        let frame = match Frame::decode(&mut tls) {
            Ok(f) => f,
            Err(_) => break,
        };
        match &frame.payload {
            FramePayload::Settings { ack, .. } => {
                let mut c = cap.lock().unwrap();
                if *ack {
                    c.settings_acks += 1;
                } else {
                    c.settings_frames += 1;
                }
                drop(c);
                if !*ack {
                    let ack = Frame {
                        header: FrameHeader {
                            length: 0,
                            frame_type: FrameType::Settings,
                            flags: flags::SETTINGS_ACK,
                            stream_id: 0,
                        },
                        payload: FramePayload::Settings { settings: Vec::new(), ack: true },
                    };
                    if ack.write_to(&mut tls).is_err() {
                        break;
                    }
                    let _ = tls.flush();
                }
            }
            FramePayload::WindowUpdate { .. } => {
                cap.lock().unwrap().window_updates += 1;
            }
            FramePayload::Headers { header_block, .. } => {
                let sid = frame.header.stream_id;
                {
                    let mut c = cap.lock().unwrap();
                    c.requests += 1;
                    c.stream_ids.push(sid);
                }
                // Decode enough to verify no pre-navigation request and reply 200.
                let mut dec = net::h2::Decoder::new();
                let _ = dec.decode(header_block);
                let block = encoder.encode(&[
                    (":status".to_string(), "200".to_string()),
                    ("content-length".to_string(), RESPONSE_BODY.len().to_string()),
                ]);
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
                        data: RESPONSE_BODY.to_vec(),
                        padded: false,
                        end_stream: true,
                    },
                };
                if h.write_to(&mut tls).is_err() || d.write_to(&mut tls).is_err() {
                    break;
                }
                let _ = tls.flush();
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
                if ack.write_to(&mut tls).is_err() {
                    break;
                }
                let _ = tls.flush();
            }
            FramePayload::GoAway { .. } => break,
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP/1.1 fixture (TLS ALPN http/1.1)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct H1Cap {
    conns: usize,
    requests: usize,
    /// Application (post-TLS) bytes received; must stay 0 until navigation.
    app_bytes: usize,
}

#[derive(Clone)]
struct H1Opts {
    alt_svc: Option<String>,
    close: bool,
}

struct H1Server {
    url: Url,
    cap: Arc<Mutex<H1Cap>>,
    stop: Arc<AtomicBool>,
    accept: JoinHandle<()>,
}

impl H1Server {
    fn start(mut opts: H1Opts) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind h1 fixture");
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        if let Some(alt) = &opts.alt_svc {
            opts.alt_svc = Some(alt.replace("{port}", &port.to_string()));
        }
        let cap = Arc::new(Mutex::new(H1Cap::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let cap2 = Arc::clone(&cap);
        let stop2 = Arc::clone(&stop);
        let accept = thread::spawn(move || {
            listener.set_nonblocking(true).ok();
            let cfg = Arc::new(server_config(&[b"http/1.1"]));
            while !stop2.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).ok();
                        stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
                        stream.set_nodelay(true).ok();
                        cap2.lock().unwrap().conns += 1;
                        let cfg = Arc::clone(&cfg);
                        let cap = Arc::clone(&cap2);
                        let opts = opts.clone();
                        thread::spawn(move || serve_h1_conn(stream, cfg, cap, opts));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: Url::parse(&format!("https://127.0.0.1:{port}/")).unwrap(),
            cap,
            stop,
            accept,
        }
    }

    fn shutdown(self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.accept.join();
    }
}

fn serve_h1_conn(
    stream: TcpStream,
    cfg: Arc<ServerConfig>,
    cap: Arc<Mutex<H1Cap>>,
    opts: H1Opts,
) {
    let conn = match ServerConnection::new(cfg) {
        Ok(c) => c,
        Err(_) => return,
    };
    let mut tls = StreamOwned::new(conn, stream);
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        match tls.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                cap.lock().unwrap().app_bytes += n;
                buf.extend_from_slice(&chunk[..n]);
                while let Some(pos) = find(&buf, b"\r\n\r\n") {
                    let head_end = pos + 4;
                    let _head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    buf.drain(..head_end);
                    cap.lock().unwrap().requests += 1;
                    let mut resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n",
                        RESPONSE_BODY.len()
                    );
                    if let Some(alt) = &opts.alt_svc {
                        resp.push_str(&format!("Alt-Svc: {alt}\r\n"));
                    }
                    if opts.close {
                        resp.push_str("Connection: close\r\n");
                    }
                    resp.push_str("\r\n");
                    if tls.write_all(resp.as_bytes()).is_err()
                        || tls.write_all(RESPONSE_BODY).is_err()
                        || tls.flush().is_err()
                    {
                        return;
                    }
                    if opts.close {
                        return;
                    }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn w446a_h2_prewarm_preface_then_nav_reuses_socket_without_request_first() {
    let server = H2Server::start();
    let identity = "w446a-h2-main";
    let config = cfg(identity);
    let handle = prewarm_with_config(config.clone(), server.url.as_str(), Some("https"));
    let res = handle
        .wait_timeout(Duration::from_secs(3))
        .expect("prewarm resolved");
    assert_eq!(res.kind, PrewarmKind::Connected, "result: {res:?}");
    assert_eq!(res.protocol.as_deref(), Some("h2"));
    assert!(res.total_ms > 0.0);

    // Let the server thread consume the client preface/SETTINGS.
    thread::sleep(Duration::from_millis(40));
    {
        let c = server.cap.lock().unwrap();
        assert_eq!(c.conns, 1, "exactly one TCP+TLS handshake");
        assert_eq!(c.requests, 0, "NO request/HEADERS before navigation");
        assert_eq!(c.preface.len(), 24, "h2 connection preface went out during prewarm");
        assert!(c.settings_frames >= 1, "client SETTINGS preface sent during prewarm");
    }

    // TLS ticket capture: when the bounded pump read the server's first
    // flight, the TLS 1.3 NewSessionTicket was harvested into the
    // (profile, identity, host:port) partition.
    if res.pumped_settings {
        let key = cache_key_for(
            "127.0.0.1",
            Some(server.port),
            identity,
            config.tls.persona_profile.name(),
        );
        assert!(
            session_store().session_id(&key).is_some(),
            "pumped TLS 1.3 ticket must be harvested under the scope partition"
        );
    }

    // Navigation: a fresh Client on the same scope picks up the warm socket.
    let mut client = Client::new(config.clone()).expect("nav client");
    let started = Instant::now();
    let resp = client
        .fetch_once(&Request::get(server.url.clone()))
        .expect("nav fetch");
    let nav_ms = started.elapsed().as_secs_f64() * 1e3;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, RESPONSE_BODY);
    let hops = client.take_request_timings();
    let hop = hops.last().expect("nav hop timing");
    assert!(hop.pooled, "nav used the prewarmed pooled connection");
    assert!(
        hop.t_tls_ms < 5.0,
        "nav paid no TLS handshake (t_tls={:.2}ms, nav={nav_ms:.2}ms)",
        hop.t_tls_ms
    );
    assert!(
        hop.t_tcp_ms < 5.0,
        "nav paid no TCP connect (t_tcp={:.2}ms)",
        hop.t_tcp_ms
    );

    thread::sleep(Duration::from_millis(30));
    {
        let c = server.cap.lock().unwrap();
        assert_eq!(c.conns, 1, "nav reused the prewarmed socket");
        assert_eq!(c.requests, 1, "one request after navigation");
        assert_eq!(c.stream_ids, vec![1], "request is stream 1 on the prewarmed h2 conn");
    }
    server.shutdown();
}

#[test]
fn w446a_h1_prewarm_sends_zero_app_bytes_until_nav() {
    let server = H1Server::start(H1Opts { alt_svc: None, close: false });
    let identity = "w446a-h1-main";
    let config = cfg(identity);
    let handle = prewarm_with_config(config.clone(), server.url.as_str(), Some("https"));
    let res = handle
        .wait_timeout(Duration::from_secs(3))
        .expect("prewarm resolved");
    assert_eq!(res.kind, PrewarmKind::Connected, "result: {res:?}");
    assert_eq!(res.protocol.as_deref(), Some("h1"));

    thread::sleep(Duration::from_millis(40));
    {
        let c = server.cap.lock().unwrap();
        assert_eq!(c.conns, 1);
        assert_eq!(c.app_bytes, 0, "no request/header bytes before navigation");
        assert_eq!(c.requests, 0);
    }

    let mut client = Client::new(config.clone()).expect("nav client");
    let resp = client
        .fetch_once(&Request::get(server.url.clone()))
        .expect("nav fetch");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, RESPONSE_BODY);
    let hops = client.take_request_timings();
    let hop = hops.last().unwrap();
    assert!(hop.pooled, "h1 nav reused the prewarmed socket");
    assert!(hop.t_tls_ms < 5.0, "t_tls={:.2}", hop.t_tls_ms);

    thread::sleep(Duration::from_millis(30));
    {
        let c = server.cap.lock().unwrap();
        assert_eq!(c.conns, 1, "nav reused the prewarmed h1 socket");
        assert_eq!(c.requests, 1);
    }
    server.shutdown();
}

#[test]
fn w446a_double_prewarm_opens_one_handshake_and_reuses_after() {
    let server = H2Server::start();
    let identity = "w446a-double";
    let config = cfg(identity);
    let a = prewarm_with_config(config.clone(), server.url.as_str(), None);
    let b = prewarm_with_config(config.clone(), server.url.as_str(), None);
    let ra = a.wait_timeout(Duration::from_secs(3)).unwrap();
    let rb = b.wait_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(ra.kind, PrewarmKind::Connected, "{ra:?}");
    assert_eq!(rb.kind, PrewarmKind::Connected, "{rb:?}");
    thread::sleep(Duration::from_millis(30));
    assert_eq!(server.cap.lock().unwrap().conns, 1, "concurrent double prewarm = one handshake");

    // Drop the handles (worker done) and prewarm again: pool already holds the
    // live shared driver, so the new call resolves Reused with no new socket.
    drop(a);
    drop(b);
    let c = prewarm_with_config(config.clone(), server.url.as_str(), None);
    let rc = c.wait_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(rc.kind, PrewarmKind::Reused, "{rc:?}");
    thread::sleep(Duration::from_millis(20));
    assert_eq!(server.cap.lock().unwrap().conns, 1, "post-ready prewarm reused the socket");
    server.shutdown();
}

#[test]
fn w446a_cancel_pending_resolves_immediately_and_never_pools() {
    // Accept TCP but never answer the TLS handshake.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = Arc::clone(&stop);
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted2 = Arc::clone(&accepted);
    let srv = thread::spawn(move || {
        listener.set_nonblocking(true).ok();
        let mut held: Vec<TcpStream> = Vec::new();
        while !stop2.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((s, _)) => {
                    accepted2.fetch_add(1, Ordering::SeqCst);
                    held.push(s);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
        drop(held);
    });
    let url = Url::parse(&format!("https://127.0.0.1:{}/", addr.port())).unwrap();
    let identity = "w446a-cancel-pending";
    let mut config = cfg(identity);
    config.read_timeout = Duration::from_millis(250);
    config.connect_timeout = Duration::from_millis(250);
    let handle = prewarm_with_config(config.clone(), url.as_str(), None);
    let deadline = Instant::now() + Duration::from_secs(2);
    while accepted.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 1, "prewarm started the TCP connect");
    let t0 = Instant::now();
    assert!(handle.cancel(), "pending cancel returns true");
    let res = handle.wait_timeout(Duration::from_millis(200)).expect("resolved promptly");
    assert_eq!(res.kind, PrewarmKind::Cancelled, "{res:?}");
    assert!(t0.elapsed() < Duration::from_millis(150), "cancel does not wait for handshake");
    assert!(!handle.cancel(), "second cancel is false");

    let probe = Client::new(config.clone()).expect("probe client");
    assert_eq!(probe.idle_count(), 0, "cancelled prewarm pooled nothing");
    // Let the worker's bounded handshake read timeout fire and close.
    thread::sleep(Duration::from_millis(350));
    assert_eq!(probe.idle_count(), 0);
    stop.store(true, Ordering::Relaxed);
    let _ = srv.join();
}

#[test]
fn w446a_cancel_pooled_unused_evicts_socket() {
    let server = H2Server::start();
    let identity = "w446a-cancel-ready";
    let config = cfg(identity);
    let handle = prewarm_with_config(config.clone(), server.url.as_str(), None);
    let res = handle.wait_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(res.kind, PrewarmKind::Connected, "{res:?}");
    let probe = Client::new(config.clone()).expect("probe client");
    assert!(probe.idle_count() >= 1, "prewarmed conn is pooled");
    assert!(handle.cancel(), "cancel evicts unused pooled socket");
    assert_eq!(probe.idle_count(), 0, "socket evicted");
    assert!(!handle.cancel(), "second cancel is false");

    // A navigation after cancel pays a fresh handshake (2nd accept), proving
    // the cancelled socket really closed.
    let mut nav = Client::new(config.clone()).expect("nav client");
    let resp = nav.fetch_once(&Request::get(server.url.clone())).expect("fetch");
    assert_eq!(resp.status, 200);
    assert_eq!(server.cap.lock().unwrap().conns, 2, "fresh connection after cancel");
    server.shutdown();
}

#[test]
fn w446a_unused_prewarm_idle_closes_within_bound() {
    let _env = EnvGuard::set("KYVELIX_NET_PREWARM_IDLE_MS", "120");
    let server = H2Server::start();
    let identity = "w446a-idle";
    let config = cfg(identity);
    let handle = prewarm_with_config(config.clone(), server.url.as_str(), None);
    let res = handle.wait_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(res.kind, PrewarmKind::Connected, "{res:?}");
    let probe = Client::new(config.clone()).expect("probe client");
    assert!(probe.idle_count() >= 1, "pooled before idle expiry");
    let deadline = Instant::now() + Duration::from_secs(2);
    while probe.idle_count() > 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(probe.idle_count(), 0, "reaper removed the unused prewarmed socket");
    // Idle-close does not poison the scope: a fresh prewarm works again.
    let again = prewarm_with_config(config.clone(), server.url.as_str(), None);
    let res2 = again.wait_timeout(Duration::from_secs(3)).unwrap();
    assert!(
        matches!(res2.kind, PrewarmKind::Connected | PrewarmKind::Reused),
        "{res2:?}"
    );
    server.shutdown();
}

#[test]
fn w446a_identity_isolation_never_shares_a_prewarmed_socket() {
    let server = H2Server::start();
    let cfg_a = cfg("w446a-iso-a");
    let cfg_b = cfg("w446a-iso-b");
    let handle = prewarm_with_config(cfg_a.clone(), server.url.as_str(), None);
    let res = handle.wait_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(res.kind, PrewarmKind::Connected, "{res:?}");

    // Identity B must NOT reuse A's pooled shared h2 driver.
    let mut client_b = Client::new(cfg_b.clone()).expect("B client");
    let resp = client_b.fetch_once(&Request::get(server.url.clone())).expect("B fetch");
    assert_eq!(resp.status, 200);
    thread::sleep(Duration::from_millis(30));
    assert_eq!(server.cap.lock().unwrap().conns, 2, "B opened its own connection");

    // Identity A's navigation reuses A's prewarmed socket (still 2 accepts).
    let mut client_a = Client::new(cfg_a.clone()).expect("A client");
    let resp = client_a.fetch_once(&Request::get(server.url.clone())).expect("A fetch");
    assert_eq!(resp.status, 200);
    thread::sleep(Duration::from_millis(30));
    {
        let c = server.cap.lock().unwrap();
        assert_eq!(c.conns, 2, "A reused its own prewarmed socket; B never shared");
        assert_eq!(c.requests, 2, "one request per identity");
    }
    server.shutdown();
}

#[test]
fn w446a_kill_switch_disables_all_io() {
    let _env = EnvGuard::set("KYVELIX_NET_PREWARM", "0");
    let server = H2Server::start();
    let config = cfg("w446a-kill");
    let handle = prewarm_with_config(config, server.url.as_str(), None);
    let res = handle.wait_timeout(Duration::from_millis(300)).expect("immediate");
    assert_eq!(res.kind, PrewarmKind::Disabled, "{res:?}");
    let scope = PrewarmScope::new(TlsConfig::default().persona_profile, "w446a-kill-scope");
    let via_scope = net::prewarm(&scope, server.url.as_str(), None);
    assert_eq!(via_scope.wait_timeout(Duration::from_millis(200)).unwrap().kind, PrewarmKind::Disabled);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(server.cap.lock().unwrap().conns, 0, "kill switch opens no socket");
    server.shutdown();
}

#[test]
fn w446a_unshared_default_identity_skips_connect() {
    let server = H2Server::start();
    let mut config = cfg("w446a-unshared");
    config.tls.identity = "default".to_string();
    let handle = prewarm_with_config(config, server.url.as_str(), None);
    let res = handle.wait_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(res.kind, PrewarmKind::Unshared, "{res:?}");
    thread::sleep(Duration::from_millis(30));
    assert_eq!(server.cap.lock().unwrap().conns, 0, "no wasted handshake for unshareable scope");
    server.shutdown();
}

#[test]
fn w446a_alt_svc_h3_target_skips_tcp_prewarm() {
    let server = H1Server::start(H1Opts {
        alt_svc: Some("h3=\":{port}\"; ma=3600".to_string()),
        close: true,
    });
    // Learn an Alt-Svc h3 advertisement on this origin under the scope through
    // a normal h1 fetch (connection closes, so the pool stays empty).
    let identity = "w446a-h3skip";
    let config = cfg(identity);
    let mut learner = Client::new(config.clone()).expect("learner");
    let resp = learner
        .fetch_once(&Request::get(server.url.clone()))
        .expect("learn alt-svc");
    assert_eq!(resp.status, 200);
    assert!(learner.h3_target_for(&server.url).is_some(), "h3 target learned");
    learner.trim_idle();
    assert_eq!(learner.idle_count(), 0, "h1 close left no pooled socket");

    let handle = prewarm_with_config(config.clone(), server.url.as_str(), None);
    let res = handle.wait_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(res.kind, PrewarmKind::SkippedH3, "{res:?}");
    thread::sleep(Duration::from_millis(40));
    assert_eq!(server.cap.lock().unwrap().conns, 1, "no TCP socket opened for the h3 origin");
    server.shutdown();
}
