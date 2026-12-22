//! KYVELIX-W138A: TLS session resumption — loopback proof + cache-keying.
//!
//! W137A flagged that the engine never resumed: every reconnect to an origin
//! paid a full handshake, where Chrome pays an abbreviated one. These tests
//! drive the REAL client path (`net::TlsConnector::wrap_with_alpn_on`) against
//! a loopback rustls fixture server and prove the second connection resumes.
//!
//! Two independent signals are asserted, because either alone could lie:
//!
//!  * **client side** — `TlsStream::session_reused()` is BoringSSL's own verdict
//!    (set from the ServerHello's PSK / session-id echo).
//!  * **server side** — the fixture counts the bytes IT wrote. A full handshake
//!    ships the whole certificate chain (kilobytes); a resumed one ships
//!    ServerHello + EncryptedExtensions + Finished (a couple hundred bytes).
//!
//! The live-network measurement (N reconnects to a real origin) lives in
//! `live_resumption_is_faster_than_full_handshake` and is `#[ignore]`d so the
//! offline suite stays hermetic; run it with `--ignored`.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use net::tls::session::{cache_key, cache_key_for, session_store, SessionReusePolicy};
use net::{TlsConfig, TlsConnector};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

/// Self-signed fixture certificate (shared with the other live tests here).
const CERT_PEM: &str = include_str!("../examples/ja3_prototype_cert.pem");
const KEY_PEM: &str = include_str!("../examples/ja3_prototype_key.pem");

/// Application-data payload the fixture sends right after its handshake.
///
/// This is what makes the client's first `SSL_read` pump the peer's
/// `NewSessionTicket` through `tls13_post_handshake` — and therefore what makes
/// the harvest callback fire. Without a read, a TLS 1.3 ticket is never seen.
const APP_DATA: &[u8] = b"KYVELIX-W138A-OK";

/// How long a fixture server blocks on I/O before giving up.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Byte-counting socket + fixture server
// ---------------------------------------------------------------------------

/// A `TcpStream` that counts every byte that crosses it.
struct CountingStream {
    inner: TcpStream,
    written: Arc<AtomicUsize>,
    read: Arc<AtomicUsize>,
}

impl Read for CountingStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.fetch_add(n, Ordering::SeqCst);
        Ok(n)
    }
}

impl Write for CountingStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written.fetch_add(n, Ordering::SeqCst);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// What one fixture connection observed.
#[derive(Debug, Clone, Default)]
struct ConnStats {
    /// Bytes the SERVER wrote (handshake flight + app data).
    server_wrote: usize,
    /// Bytes the server read (the client's flight).
    server_read: usize,
}

/// A loopback TLS server: handshake, one app-data write, then drain to EOF.
///
/// `stats` is pushed to once per accepted connection, in accept order, so the
/// test can line each entry up with the connection it opened.
///
/// `cfg` MUST be one shared `Arc<ServerConfig>` for the whole fixture: rustls
/// keeps issued tickets in `ServerConfig::session_storage`, so a per-connection
/// config would give every connection its own cache and never accept a
/// resumption.
fn tls_server(
    listener: TcpListener,
    cfg: Arc<ServerConfig>,
    stats: Arc<std::sync::Mutex<Vec<ConnStats>>>,
    max_conns: usize,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        for _ in 0..max_conns {
            let Ok((stream, _)) = listener.accept() else { break };
            stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
            stream.set_nodelay(true).ok();
            let written = Arc::new(AtomicUsize::new(0));
            let read = Arc::new(AtomicUsize::new(0));
            let counting = CountingStream {
                inner: stream,
                written: Arc::clone(&written),
                read: Arc::clone(&read),
            };
            let conn = match ServerConnection::new(Arc::clone(&cfg)) {
                Ok(c) => c,
                Err(_) => break,
            };
            let mut tls = StreamOwned::new(conn, counting);
            // The first write drives the whole handshake (rustls completes it
            // inside `complete_io`), then carries the app-data payload.
            let _ = tls.write_all(APP_DATA);
            let _ = tls.flush();
            // Drain whatever the client sends so it can finish cleanly.
            let mut sink = [0u8; 256];
            while tls.read(&mut sink).unwrap_or(0) > 0 {}
            stats.lock().expect("stats lock").push(ConnStats {
                server_wrote: written.load(Ordering::SeqCst),
                server_read: read.load(Ordering::SeqCst),
            });
        }
    })
}

/// W390A: the partition the default `TlsConfig` connector uses.
fn session_key(host: &str, port: u16, identity: &str) -> net::tls::session::CacheKey {
    cache_key_for(
        host,
        Some(port),
        identity,
        TlsConfig::default().persona_profile.name(),
    )
}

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
    // Offer both so the client's ALPN branch is exercised either way.
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    cfg
}

/// A connector in danger mode (the fixture cert is self-signed).
fn test_connector() -> TlsConnector {
    let cfg = TlsConfig {
        danger_accept_invalid_certs: true,
        ..TlsConfig::default()
    };
    TlsConnector::new(&cfg).expect("connector builds")
}

/// Opens one TLS connection to `addr` and returns
/// `(session_reused, negotiated_alpn)`.
///
/// `read_app_data` controls whether the fixture's payload is read back. That
/// read is what pumps the peer's `NewSessionTicket` through the harvest
/// callback, so passing `false` gives a connection that offers a session but
/// harvests nothing — which is how the reuse-policy tests observe retirement
/// directly instead of through a refresh that would mask it.
fn connect_once(
    connector: &TlsConnector,
    addr: std::net::SocketAddr,
    name: &str,
    read_app_data: bool,
) -> (bool, Option<String>) {
    let tcp = TcpStream::connect(addr).expect("connect to fixture");
    tcp.set_read_timeout(Some(IO_TIMEOUT)).ok();
    let (mut tls, alpn) = connector
        .wrap_with_alpn_on(tcp, name, Some(addr.port()), None)
        .expect("TLS handshake");
    if read_app_data {
        let mut buf = [0u8; APP_DATA.len()];
        tls.read_exact(&mut buf).expect("read fixture app data");
        assert_eq!(&buf, APP_DATA, "fixture payload must round-trip");
    }
    (tls.session_reused(), alpn)
}

/// [`connect_once`] that always reads (the normal client shape).
fn connect(connector: &TlsConnector, addr: std::net::SocketAddr) -> (bool, Option<String>) {
    connect_once(connector, addr, "localhost", true)
}

/// Loopback timing: N reconnects, full vs resumed handshake wall-clock.
///
/// Loopback RTT is ~0, so the gap here is pure handshake work (the certificate
/// exchange and the key exchange that a resumed connection skips) with no
/// network noise — the cleanest isolation of what resumption actually buys.
/// The live-network counterpart is `live_resumption_is_faster_than_full_handshake`.
#[test]
fn loopback_resumption_is_faster_than_full_handshake() {
    const N: usize = 10;
    session_store().clear();
    let (addr, _stats, server) = fixture(N);
    let connector = test_connector();

    let mut full_ms = Vec::new();
    let mut resumed_ms = Vec::new();
    let mut flags = Vec::new();
    for _ in 0..N {
        let t0 = std::time::Instant::now();
        let (reused, _) = connect(&connector, addr);
        let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
        flags.push(reused);
        if reused {
            resumed_ms.push(elapsed);
        } else {
            full_ms.push(elapsed);
        }
    }

    assert!(!flags[0], "first connection must be a full handshake");
    assert!(
        flags[1..].iter().all(|r| *r),
        "every reconnect must resume, got {flags:?}"
    );
    assert_eq!(full_ms.len(), 1);
    assert_eq!(resumed_ms.len(), N - 1);

    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
    let full = full_ms[0];
    let resumed = mean(&resumed_ms);
    eprintln!(
        "W138A loopback timing N={N}: full={full:.2}ms resumed_mean={resumed:.2}ms \
         speedup={:.2}x resumed_all={:?}",
        full / resumed,
        resumed_ms.iter().map(|v| (v * 100.0).round() / 100.0).collect::<Vec<_>>()
    );
    assert!(
        resumed < full,
        "resumed handshake must be cheaper: full={full:.2}ms resumed={resumed:.2}ms"
    );

    let _ = TcpStream::connect(addr);
    server.join().expect("fixture thread joins");
}

/// Binds a loopback listener and serves `max_conns` TLS connections on it.
fn fixture(max_conns: usize) -> (std::net::SocketAddr, Arc<std::sync::Mutex<Vec<ConnStats>>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let stats = Arc::new(std::sync::Mutex::new(Vec::new()));
    let handle = tls_server(listener, Arc::new(server_config()), Arc::clone(&stats), max_conns);
    (addr, stats, handle)
}

/// Waits for the fixture to have recorded `n` connections.
fn wait_for(stats: &Arc<std::sync::Mutex<Vec<ConnStats>>>, n: usize) -> Vec<ConnStats> {
    for _ in 0..200 {
        let got = stats.lock().expect("stats lock").clone();
        if got.len() >= n {
            return got;
        }
        thread::sleep(Duration::from_millis(25));
    }
    stats.lock().expect("stats lock").clone()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn second_connection_to_same_origin_is_abbreviated() {
    session_store().clear();
    let (addr, stats, server) = fixture(2);
    let connector = test_connector();

    // Connection 1: cold cache → full handshake.
    let (reused1, _alpn) = connect(&connector, addr);
    // Connection 2: same origin → must resume.
    let (reused2, _alpn) = connect(&connector, addr);

    assert!(!reused1, "first connection must be a full handshake");
    assert!(reused2, "second connection to the same origin must resume");

    // The cache must now hold exactly one session, keyed host:port.
    let keys = session_store().keys();
    assert_eq!(keys, vec![session_key("localhost", addr.port(), "default")]);
    assert_eq!(session_store().offers(&session_key("localhost", addr.port(), "default")), 1);

    // Server-side corroboration: the resumed flight is far smaller because it
    // carries no certificate chain.
    let recorded = wait_for(&stats, 2);
    assert_eq!(recorded.len(), 2, "fixture must have served both connections");
    let full = recorded[0].server_wrote;
    let resumed = recorded[1].server_wrote;
    assert!(
        resumed < full / 2,
        "resumed handshake must write far fewer bytes: full={full} resumed={resumed}"
    );
    eprintln!(
        "W138A loopback: full handshake wrote {full} B / read {full_read} B, \
         resumed wrote {resumed} B / read {resumed_read} B",
        full_read = recorded[0].server_read,
        resumed_read = recorded[1].server_read,
    );

    // Wake the accept loop so the thread is joinable.
    let _ = TcpStream::connect(addr);
    server.join().expect("fixture thread joins");
}

#[test]
fn harvest_requires_a_read_after_the_handshake() {
    // The TLS 1.3 ticket arrives as a post-handshake message; BoringSSL only
    // processes it during `SSL_read`. A client that handshakes and immediately
    // closes never harvests, so this is the exact shape of the bug W137A found.
    session_store().clear();
    let (addr, _stats, server) = fixture(1);
    let connector = test_connector();

    let tcp = TcpStream::connect(addr).expect("connect");
    let (mut tls, _alpn) = connector
        .wrap_with_alpn_on(tcp, "localhost", Some(addr.port()), None)
        .expect("handshake");
    // No read yet: the ticket has not been processed.
    // (We cannot assert emptiness here — a previous test in this binary may
    // have parked a session for this key — so instead assert the POSITIVE case
    // below and rely on `second_connection_to_same_origin_is_abbreviated` for
    // the end-to-end proof.)
    let mut buf = [0u8; APP_DATA.len()];
    tls.read_exact(&mut buf).expect("read app data");
    assert!(
        session_store().acquire(&session_key("localhost", addr.port(), "default")).is_some(),
        "a session must be harvested once the NewSessionTicket has been read"
    );

    let _ = TcpStream::connect(addr);
    server.join().expect("fixture thread joins");
}

#[test]
fn different_ports_on_one_host_do_not_share_a_session() {
    // A session is bound to a server's identity; `host:8443` is a different
    // server from `host:443` as far as the cache is concerned.
    session_store().clear();
    let (addr_a, stats_a, server_a) = fixture(2);
    let (addr_b, stats_b, server_b) = fixture(2);
    let connector = test_connector();

    let (reused_a1, _) = connect(&connector, addr_a);
    let (reused_b1, _) = connect(&connector, addr_b);
    assert!(!reused_a1 && !reused_b1, "both first connections are full");

    // Two distinct cache entries, one per port.
    let keys = session_store().keys();
    assert_eq!(keys.len(), 2, "one entry per host:port, got {keys:?}");
    assert!(keys.contains(&session_key("localhost", addr_a.port(), "default")));
    assert!(keys.contains(&session_key("localhost", addr_b.port(), "default")));

    // Reconnecting to A resumes; B is untouched by A's session.
    let (reused_a2, _) = connect(&connector, addr_a);
    assert!(reused_a2, "port A must resume from its own session");

    let recorded_a = wait_for(&stats_a, 2);
    let recorded_b = wait_for(&stats_b, 1);
    assert!(recorded_a[1].server_wrote < recorded_a[0].server_wrote / 2);
    // B never saw a second connection, so it has exactly one full flight.
    assert_eq!(recorded_b.len(), 1);

    for addr in [addr_a, addr_b] {
        let _ = TcpStream::connect(addr);
    }
    server_a.join().expect("fixture A joins");
    server_b.join().expect("fixture B joins");
}

#[test]
fn single_use_policy_retires_a_session_after_one_offer() {
    session_store().clear();
    session_store().set_policy(SessionReusePolicy::SingleUse);
    let (addr, _stats, server) = fixture(3);
    let connector = test_connector();
    let key = session_key("localhost", addr.port(), "default");

    // Connection 1: cold cache → full handshake, harvests ticket T1.
    let (r1, _) = connect(&connector, addr);
    assert!(!r1);
    assert_eq!(session_store().len(), 1, "session harvested after conn 1");
    let id1 = session_store().session_id(&key).expect("T1 is cached");

    // Connection 2: offers T1 and must retire it. We deliberately DO NOT read,
    // so no fresh ticket is harvested — the retirement is observable directly
    // rather than being masked by a refresh.
    let (r2, _) = connect_once(&connector, addr, "localhost", false);
    assert!(r2, "second connection resumes from T1");
    assert_eq!(
        session_store().len(),
        0,
        "SingleUse must retire the session once it has been offered"
    );

    // Connection 3: nothing left to offer → full handshake.
    let (r3, _) = connect_once(&connector, addr, "localhost", false);
    assert!(!r3, "third connection must fall back to a full handshake");

    // And T1 is gone for good, not merely displaced.
    assert_ne!(session_store().session_id(&key), Some(id1));

    session_store().set_policy(SessionReusePolicy::Reuse);
    let _ = TcpStream::connect(addr);
    server.join().expect("fixture thread joins");
}

#[test]
fn reuse_policy_keeps_offering_the_same_session() {
    session_store().clear();
    session_store().set_policy(SessionReusePolicy::Reuse);
    let (addr, stats, server) = fixture(4);
    let connector = test_connector();
    let key = session_key("localhost", addr.port(), "default");

    let mut reused = Vec::new();
    for _ in 0..4 {
        reused.push(connect(&connector, addr).0);
    }
    assert!(!reused[0], "first is full");
    assert!(
        reused[1..].iter().all(|r| *r),
        "every subsequent connection must resume under Reuse, got {reused:?}"
    );
    let recorded = wait_for(&stats, 4);
    for (i, r) in recorded.iter().enumerate().skip(1) {
        assert!(
            r.server_wrote < recorded[0].server_wrote / 2,
            "connection {i} must be abbreviated ({} B vs {} B)",
            r.server_wrote,
            recorded[0].server_wrote
        );
    }
    eprintln!(
        "W138A loopback N=4: full={} B, resumed={:?} B",
        recorded[0].server_wrote,
        recorded[1..].iter().map(|r| r.server_wrote).collect::<Vec<_>>()
    );

    // The same session object survives the refreshes: under Reuse nothing is
    // ever retired, so the offer counter keeps climbing.
    assert_eq!(session_store().offers(&key), 3, "three reconnects, three offers");

    let _ = TcpStream::connect(addr);
    server.join().expect("fixture thread joins");
}

#[test]
fn cache_key_normalizes_and_separates_ports() {
    // Same origin spelled differently → one entry.
    assert_eq!(cache_key("Example.COM", Some(443), "default"), cache_key("example.com.", Some(443), "default"));
    assert_eq!(cache_key("localhost", Some(443), "default").origin(), "localhost:443");
    // Different port → different server → different entry.
    assert_ne!(cache_key("localhost", Some(443), "default"), cache_key("localhost", Some(8443), "default"));
    // Host-only keying (the plain `wrap_with_alpn` entry point).
    assert_eq!(cache_key("Localhost", None, "default").origin(), "localhost");
}

#[test]
fn an_unknown_origin_offers_nothing() {
    session_store().clear();
    let key = cache_key("never-contacted.example", Some(443), "default");
    assert!(session_store().acquire(&key).is_none());
    assert_eq!(session_store().len(), 0);
}

#[test]
fn clear_empties_the_cache() {
    session_store().clear();
    let (addr, _stats, server) = fixture(1);
    let connector = test_connector();
    connect(&connector, addr);
    assert_eq!(session_store().len(), 1);
    assert_eq!(session_store().clear(), 1);
    assert!(session_store().is_empty());
    let _ = TcpStream::connect(addr);
    server.join().expect("fixture thread joins");
}

/// Live measurement: N reconnects to a real origin, full vs resumed handshake.
///
/// `#[ignore]`d so the offline suite stays hermetic. Run with:
/// `cargo test -p net --test tls_session_resumption -- --ignored --test-threads=1`
#[test]
#[ignore = "needs live network"]
fn live_resumption_is_faster_than_full_handshake() {
    const ORIGIN: &str = "example.com";
    const N: usize = 10;

    session_store().clear();
    let host = ORIGIN.to_string();
    let port = 443u16;

    let connector = TlsConnector::new(&TlsConfig::default()).expect("connector builds");
    let mut full_ms = Vec::new();
    let mut resumed_ms = Vec::new();
    let mut flags = Vec::new();

    for i in 0..N {
        let t0 = std::time::Instant::now();
        let tcp = match TcpStream::connect((host.as_str(), port)) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("W138A live: connect failed on iteration {i}: {e}");
                return;
            }
        };
        tcp.set_read_timeout(Some(Duration::from_secs(10))).ok();
        let (mut tls, _alpn) = match connector.wrap_with_alpn_on(tcp, &host, Some(port), None) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("W138A live: handshake failed on iteration {i}: {e}");
                return;
            }
        };
        let elapsed = t0.elapsed();
        let reused = tls.session_reused();
        flags.push(reused);
        if reused {
            resumed_ms.push(elapsed.as_secs_f64() * 1000.0);
        } else {
            full_ms.push(elapsed.as_secs_f64() * 1000.0);
        }
        // Read a byte so the NewSessionTicket is processed and harvested.
        let mut buf = [0u8; 1];
        let _ = tls.read(&mut buf);
        drop(tls);
    }

    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len().max(1) as f64;
    eprintln!(
        "W138A live {ORIGIN}: N={N} resumed={}/{} full_mean={:.2}ms resumed_mean={:.2}ms \
         full_all={:?} resumed_all={:?}",
        resumed_ms.len(),
        N,
        mean(&full_ms),
        mean(&resumed_ms),
        full_ms.iter().map(|v| (v * 100.0).round() / 100.0).collect::<Vec<_>>(),
        resumed_ms.iter().map(|v| (v * 100.0).round() / 100.0).collect::<Vec<_>>(),
    );
    assert!(
        flags[1..].iter().all(|r| *r),
        "every reconnect after the first must resume, got {flags:?}"
    );
}