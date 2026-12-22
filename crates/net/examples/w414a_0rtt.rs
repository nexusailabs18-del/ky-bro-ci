//! KYVELIX-W414A: TLS 1.3 0-RTT latency harness + live probe.
//!
//! Modes:
//!  * `local [runs]` — loopback TLS 1.3 server that issues 0-RTT-capable
//!    tickets, behind a 75ms-per-direction delay relay (150ms RTT), measuring
//!    cold / warm-ticket (1-RTT) / 0-RTT over the real `Client` path
//!    (median/p95 wall, tls, firstbyte, total).
//!  * `seq [url] [runs]` — live probe: `runs` fresh `Client`s in one process,
//!    printing the W339A phase split + tls_resumed (for HN / Cloudflare).

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use net::tls::session::session_store;
use net::{Client, ClientConfig, Request, TlsConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection};
use url::Url;

const CERT_PEM: &str = include_str!("ja3_prototype_cert.pem");
const KEY_PEM: &str = include_str!("ja3_prototype_key.pem");
const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "local".into());
    match mode.as_str() {
        "local" => local(parse_arg(2, 9)),
        "seq" => {
            let url = std::env::args()
                .nth(2)
                .unwrap_or_else(|| "https://news.ycombinator.com/".into());
            seq(&url, parse_arg(3, 5));
        }
        other => {
            eprintln!("unknown mode {other:?} (local|seq)");
            std::process::exit(2);
        }
    }
}

fn parse_arg(idx: usize, default: usize) -> usize {
    std::env::args()
        .nth(idx)
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
        .max(1)
}

fn seq(url: &str, runs: usize) {
    let url = Url::parse(url).expect("url");
    for run in 0..runs {
        let mut cfg = ClientConfig::default();
        cfg.h3_enabled = false;
        let mut client = Client::new(cfg).expect("client");
        let started = Instant::now();
        let (resp, _) = client.fetch(Request::get(url.clone())).expect("fetch");
        let wall = started.elapsed().as_secs_f64() * 1e3;
        let t = client.take_request_timings().pop().expect("hop");
        println!(
            "W414A seq run={run} status={} body={}B wall={wall:.2} dns={:.2} tcp={:.2} tls={:.2} firstbyte={:.2} total={:.2} tls_resumed={}",
            resp.status,
            resp.body.len(),
            t.t_dns_ms,
            t.t_tcp_ms,
            t.t_tls_ms,
            t.t_first_byte_ms,
            t.t_total_ms,
            t.tls_resumed
        );
    }
}

fn local(runs: usize) {
    let cfg = server_config();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind tls");
    let upstream = listener.local_addr().expect("addr");
    let early_seen = Arc::new(AtomicUsize::new(0));
    let early_counter = Arc::clone(&early_seen);
    let server = thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            if serve_one(stream, &cfg) {
                early_counter.fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    let relay_port = start_delay_relay(upstream, Duration::from_millis(75));
    let url = Url::parse(&format!("https://127.0.0.1:{relay_port}/w414a")).expect("url");

    let mut cfg = ClientConfig::default();
    cfg.h3_enabled = false;
    cfg.tls = TlsConfig {
        danger_accept_invalid_certs: true,
        ..TlsConfig::default()
    };

    let mut cold = Vec::new();
    let mut warm = Vec::new();
    let mut zero = Vec::new();

    // Cold arm: clear the ticket cache before every fetch.
    std::env::set_var("KYVELIX_NET_TLS_0RTT", "0");
    net::reset_env_config_for_tests();
    for _ in 0..runs {
        session_store().clear();
        cold.push(one(&cfg, &url));
    }

    // Warm-ticket 1-RTT arm: one warmup harvests the ticket, 0-RTT disabled.
    session_store().clear();
    let _ = one(&cfg, &url);
    std::env::set_var("KYVELIX_NET_TLS_0RTT", "0");
    net::reset_env_config_for_tests();
    for _ in 0..runs {
        warm.push(one(&cfg, &url));
    }

    // 0-RTT arm: fresh warmup ticket, early data enabled.
    session_store().clear();
    let _ = one(&cfg, &url);
    let early_before = early_seen.load(Ordering::SeqCst);
    std::env::set_var("KYVELIX_NET_TLS_0RTT", "1");
    net::reset_env_config_for_tests();
    for _ in 0..runs {
        zero.push(one(&cfg, &url));
    }
    let early_accepted = early_seen.load(Ordering::SeqCst) - early_before;

    println!("W414A local delay=75ms/dir (150ms RTT) runs={runs} early_accepted={early_accepted}/{runs}");
    for (name, rows) in [("cold", &cold), ("warm-ticket", &warm), ("0rtt", &zero)] {
        print_arm(name, rows);
    }

    // Stop the fixture/relay threads by connecting once and exiting.
    let _ = TcpStream::connect(("127.0.0.1", relay_port));
    drop(server);
}

#[derive(Clone, Copy)]
struct Row {
    wall: f64,
    tls: f64,
    firstbyte: f64,
    total: f64,
}

fn one(cfg: &ClientConfig, url: &Url) -> Row {
    let mut client = Client::new(cfg.clone()).expect("client");
    let started = Instant::now();
    let (resp, _) = client.fetch(Request::get(url.clone())).expect("fetch");
    let wall = started.elapsed().as_secs_f64() * 1e3;
    assert_eq!(resp.status, 200);
    let t = client.take_request_timings().pop().expect("hop");
    Row {
        wall,
        tls: t.t_tls_ms,
        firstbyte: t.t_first_byte_ms,
        total: t.t_total_ms,
    }
}

fn median_p95(mut v: Vec<f64>) -> (f64, f64) {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let med = v[v.len() / 2];
    let p95 = v[(v.len() * 95 / 100).min(v.len() - 1)];
    (med, p95)
}

fn print_arm(name: &str, rows: &[Row]) {
    let vals = |f: fn(&Row) -> f64| -> Vec<f64> { rows.iter().map(f).collect() };
    let (wm, wp) = median_p95(vals(|r| r.wall));
    let (tm, tp) = median_p95(vals(|r| r.tls));
    let (fm, fp) = median_p95(vals(|r| r.firstbyte));
    let (om, op) = median_p95(vals(|r| r.total));
    println!(
        "W414A arm={name} n={} wall={wm:.1}/{wp:.1} tls={tm:.1}/{tp:.1} firstbyte={fm:.1}/{fp:.1} total={om:.1}/{op:.1} (med/p95 ms)",
        rows.len()
    );
}

fn server_config() -> Arc<ServerConfig> {
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut CERT_PEM.as_bytes())
        .expect("parse certs")
        .into_iter()
        .map(CertificateDer::from)
        .collect();
    let key_der = rustls_pemfile::pkcs8_private_keys(&mut KEY_PEM.as_bytes())
        .expect("parse key")
        .into_iter()
        .next()
        .expect("key");
    let key: PrivateKeyDer<'static> = PrivateKeyDer::Pkcs8(key_der.into());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("server config");
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    cfg.max_early_data_size = 16 * 1024;
    // True 0-RTT benefit: answer the early request alongside the server's
    // handshake flight (0.5-RTT data) instead of waiting for client Finished.
    cfg.send_half_rtt_data = true;
    // Stateful resumption is required for early data, and a reusable ticket
    // store models servers that keep a ticket valid across resumptions
    // (rather than single-use tickets that force a fresh ticket per run).
    cfg.session_storage = Arc::new(ReusableStore::default());
    Arc::new(cfg)
}

/// In-memory session store whose `take` does not consume the ticket, so the
/// fixture can measure repeated 0-RTT resumptions without waiting for the
/// client to harvest a new NewSessionTicket after a half-RTT response.
#[derive(Debug, Default)]
struct ReusableStore {
    map: std::sync::Mutex<std::collections::HashMap<Vec<u8>, Vec<u8>>>,
}

impl rustls::server::StoresServerSessions for ReusableStore {
    fn put(&self, id: Vec<u8>, sec: Vec<u8>) -> bool {
        self.map.lock().unwrap().insert(id, sec);
        true
    }
    fn get(&self, id: &[u8]) -> Option<Vec<u8>> {
        self.map.lock().unwrap().get(id).cloned()
    }
    fn take(&self, id: &[u8]) -> Option<Vec<u8>> {
        self.get(id)
    }
    fn can_cache(&self) -> bool {
        true
    }
}

/// Serve one connection; returns true when the HTTP request arrived as early data.
fn serve_one(mut stream: TcpStream, cfg: &Arc<ServerConfig>) -> bool {
    stream.set_nodelay(true).ok();
    stream
        .set_read_timeout(Some(Duration::from_millis(250)))
        .ok();
    let Ok(mut conn) = ServerConnection::new(Arc::clone(cfg)) else {
        return false;
    };
    let mut early = Vec::new();
    let mut responded = false;
    let mut tmp = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(3);
    while conn.is_handshaking() && Instant::now() < deadline {
        let mut progressed = false;
        while conn.wants_write() {
            match conn.write_tls(&mut stream) {
                Ok(n) if n > 0 => progressed = true,
                _ => break,
            }
        }
        if let Some(mut ed) = conn.early_data() {
            if let Ok(n) = ed.read(&mut tmp) {
                if n > 0 {
                    early.extend_from_slice(&tmp[..n]);
                }
            }
        }
        // Respond to the early request BEFORE the handshake completes: this is
        // the 0.5-RTT server behaviour that turns 0-RTT into a full RTT saving.
        if !responded && early.windows(4).any(|w| w == b"\r\n\r\n") {
            let _ = conn.writer().write_all(RESPONSE);
            let _ = conn.writer().flush();
            responded = true;
            while conn.wants_write() {
                if conn.write_tls(&mut stream).unwrap_or(0) == 0 {
                    break;
                }
            }
        }
        match conn.read_tls(&mut stream) {
            Ok(0) => break,
            Ok(_) => {
                if conn.process_new_packets().is_err() {
                    break;
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if !progressed && !conn.wants_write() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let early_request = !early.is_empty();
    let mut req = early;
    if req.is_empty() && !conn.is_handshaking() {
        let read_deadline = Instant::now() + Duration::from_millis(800);
        while Instant::now() < read_deadline && !req.windows(4).any(|w| w == b"\r\n\r\n") {
            match conn.reader().read(&mut tmp) {
                Ok(n) if n > 0 => {
                    req.extend_from_slice(&tmp[..n]);
                    continue;
                }
                _ => {}
            }
            match conn.read_tls(&mut stream) {
                Ok(0) => break,
                Ok(_) => {
                    if conn.process_new_packets().is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    }
    if !req.is_empty() {
        if !responded {
            let _ = conn.writer().write_all(RESPONSE);
            let _ = conn.writer().flush();
        }
        conn.send_close_notify();
        for _ in 0..8 {
            if !conn.wants_write() {
                break;
            }
            if conn.write_tls(&mut stream).unwrap_or(0) == 0 {
                break;
            }
        }
        let drain_deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < drain_deadline {
            match conn.read_tls(&mut stream) {
                Ok(0) => break,
                Ok(_) => {
                    let _ = conn.process_new_packets();
                }
                Err(_) => break,
            }
        }
        let _ = stream.shutdown(Shutdown::Both);
    }
    early_request
}

/// TCP relay adding `delay` to each direction (one-way), emulating WAN RTT.
fn start_delay_relay(upstream: SocketAddr, delay: Duration) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind relay");
    let port = listener.local_addr().expect("relay addr").port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(client) = stream else { break };
            let Ok(server) = TcpStream::connect(upstream) else {
                continue;
            };
            client.set_nodelay(true).ok();
            server.set_nodelay(true).ok();
            let (Ok(c2), Ok(s2)) = (client.try_clone(), server.try_clone()) else {
                continue;
            };
            spawn_pipe(c2, server, delay);
            spawn_pipe(s2, client, delay);
        }
    });
    port
}

fn spawn_pipe(mut from: TcpStream, mut to: TcpStream, delay: Duration) {
    thread::spawn(move || {
        let (tx, rx) = mpsc::channel::<(Instant, Vec<u8>)>();
        let writer = thread::spawn(move || {
            for (due, data) in rx {
                let now = Instant::now();
                if due > now {
                    thread::sleep(due - now);
                }
                if to.write_all(&data).is_err() {
                    break;
                }
            }
        });
        let mut buf = [0u8; 16384];
        loop {
            match from.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let due = Instant::now() + delay;
                    if tx.send((due, buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        drop(tx);
        let _ = writer.join();
    });
}
