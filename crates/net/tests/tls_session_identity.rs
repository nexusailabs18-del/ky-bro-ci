//! KYVELIX-W139A: identity-partitioned TLS session resumption.
//!
//! The session cache is **process-global** (one `session_store()` for the whole
//! engine), so W138A's per-origin keying alone was a correlation leak: a ticket
//! harvested by one persona would be offered to every other persona talking to
//! the same origin (readme §16.1.6 — "cross-identity reuse = correlation
//! leak"). W139A closes it by keying the cache on `(origin, identity)`.
//!
//! These tests drive the REAL client path (`net::TlsConnector::wrap_with_alpn_on`)
//! against a loopback rustls fixture server — the same server, the same port,
//! the same certificate, the same ticket store — and vary ONLY the client's
//! identity. Two independent signals are asserted, because either alone could
//! lie:
//!
//!  * **client side** — `TlsStream::session_reused()` is BoringSSL's own
//!    verdict (set from the ServerHello's PSK / session-id echo).
//!  * **server side** — the fixture counts the bytes IT wrote. A full handshake
//!    ships the whole certificate chain (kilobytes); a resumed one ships
//!    ServerHello + EncryptedExtensions + Finished (a couple hundred bytes).
//!
//! The server would happily resume both identities (it is one server with one
//! ticket store); the isolation is entirely the client's, which is the point.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use kyvelix_fp::persona::PersonaProfile;
use net::tls::session::{cache_key_for, session_store, DEFAULT_IDENTITY};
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
const APP_DATA: &[u8] = b"KYVELIX-W139A-OK";

/// How long a fixture server blocks on I/O before giving up.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// The two identities under test. They are opaque strings — `cdp` will later
/// hand real persona ids here; nothing in `net` cares what they spell.
const IDENTITY_A: &str = "persona-a";
const IDENTITY_B: &str = "persona-b";

// ---------------------------------------------------------------------------
// Byte-counting socket + fixture server (same harness as W138A's)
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
/// resumption. Sharing it across identities is deliberate — the server is one
/// server, so any isolation observed below is the CLIENT's doing.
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

/// A connector running under `identity` in danger mode (self-signed fixture
/// cert). This is the whole W139A surface: one string on `TlsConfig`.
fn connector_with_identity(identity: &str) -> TlsConnector {
    let cfg = TlsConfig {
        danger_accept_invalid_certs: true,
        identity: identity.to_string(),
        ..TlsConfig::default()
    };
    TlsConnector::new(&cfg).expect("connector builds")
}

/// W390A: the partition a default-profile connector uses.
fn session_key(host: &str, port: u16, identity: &str) -> net::tls::session::CacheKey {
    cache_key_for(
        host,
        Some(port),
        identity,
        TlsConfig::default().persona_profile.name(),
    )
}

/// Opens one TLS connection to `addr` under `connector` and returns
/// `(session_reused, negotiated_alpn)`.
fn connect_once(
    connector: &TlsConnector,
    addr: std::net::SocketAddr,
    name: &str,
) -> (bool, Option<String>) {
    let tcp = TcpStream::connect(addr).expect("connect to fixture");
    tcp.set_read_timeout(Some(IO_TIMEOUT)).ok();
    let (mut tls, alpn) = connector
        .wrap_with_alpn_on(tcp, name, Some(addr.port()), None)
        .expect("TLS handshake");
    let mut buf = [0u8; APP_DATA.len()];
    tls.read_exact(&mut buf).expect("read fixture app data");
    assert_eq!(&buf, APP_DATA, "fixture payload must round-trip");
    (tls.session_reused(), alpn)
}

/// [`connect_once`] against `localhost` (the fixture's server name).
fn connect(connector: &TlsConnector, addr: std::net::SocketAddr) -> (bool, Option<String>) {
    connect_once(connector, addr, "localhost")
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

/// True when a recorded flight is a FULL handshake (it shipped the certificate
/// chain, so it wrote at least half of the first connection's bytes).
///
/// A resumed flight is ServerHello + EncryptedExtensions + Finished — a couple
/// of hundred bytes against the multi-kilobyte chain, so "≥ half of the full
/// flight" separates the two with a wide margin (the W138A suite asserts the
/// resumed side is < half).
fn is_full_flight(recorded: &ConnStats, full: &ConnStats) -> bool {
    recorded.server_wrote * 2 >= full.server_wrote
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn two_identities_to_one_origin_never_share_a_session() {
    // THE W139A regression test. One server, one port, one certificate, one
    // ticket store — only the client identity differs. Identity B must pay a
    // FULL handshake even though identity A has a perfectly good resumable
    // session for that exact origin sitting in the process-global cache.
    session_store().clear();
    let (addr, stats, server) = fixture(4);
    let a = connector_with_identity(IDENTITY_A);
    let b = connector_with_identity(IDENTITY_B);
    let key_a = session_key("localhost", addr.port(), IDENTITY_A);
    let key_b = session_key("localhost", addr.port(), IDENTITY_B);

    // 1. A, cold cache → full handshake, harvests ticket T_A.
    let (r1, _) = connect(&a, addr);
    assert!(!r1, "identity A's first connection must be a full handshake");

    // 2. B, same origin, cold *for B* → must be a FULL handshake. This is the
    //    leak: before W139A the process-global cache handed A's ticket to B.
    let (r2, _) = connect(&b, addr);
    assert!(
        !r2,
        "identity B must NOT resume identity A's session (cross-identity reuse \
         is a correlation leak)"
    );

    // 3 + 4. Each identity then resumes on its OWN session.
    let (r3, _) = connect(&a, addr);
    let (r4, _) = connect(&b, addr);
    assert!(r3, "identity A must resume from its own session");
    assert!(r4, "identity B must resume from its own session");

    // Server-side corroboration: connection 2 wrote a full flight (certificate
    // chain included), while 3 and 4 are abbreviated.
    let recorded = wait_for(&stats, 4);
    assert_eq!(recorded.len(), 4, "fixture must have served all four connections");
    let full = &recorded[0];
    assert!(
        is_full_flight(&recorded[1], full),
        "identity B's first connection must be a FULL handshake: \
         full={} B, B={} B",
        full.server_wrote,
        recorded[1].server_wrote
    );
    for (i, r) in recorded.iter().enumerate().skip(2) {
        assert!(
            !is_full_flight(r, full),
            "connection {i} must be abbreviated ({} B vs full {} B)",
            r.server_wrote,
            full.server_wrote
        );
    }
    eprintln!(
        "W139A isolation: full(A)={} B / read {} B, B-first={} B / read {} B, \
         A-resume={} B / read {} B, B-resume={} B / read {} B",
        recorded[0].server_wrote,
        recorded[0].server_read,
        recorded[1].server_wrote,
        recorded[1].server_read,
        recorded[2].server_wrote,
        recorded[2].server_read,
        recorded[3].server_wrote,
        recorded[3].server_read,
    );

    // The cache holds exactly two entries — one per identity, same origin.
    let mut keys = session_store().keys();
    keys.sort_by(|x, y| x.identity().cmp(y.identity()));
    assert_eq!(keys, vec![key_a.clone(), key_b.clone()], "one cache entry per identity");
    assert_eq!(session_store().offers(&key_a), 1, "A offered once (connection 3)");
    assert_eq!(session_store().offers(&key_b), 1, "B offered once (connection 4)");
    // And the two entries hold DIFFERENT sessions (the server issued a fresh
    // ticket per handshake), so neither identity can be handed the other's.
    assert_ne!(
        session_store().session_id(&key_a),
        session_store().session_id(&key_b),
        "the two identities must not share a session object"
    );

    let _ = TcpStream::connect(addr);
    server.join().expect("fixture thread joins");
}

#[test]
fn same_identity_resumes_across_connector_instances() {
    // The partition is the IDENTITY, not the connector: two independently
    // built connectors (two `SSL_CTX`s) under the same identity share the
    // process-global cache, so the second one resumes. This is what makes the
    // feature usable — `cdp` will build one connector per target.
    session_store().clear();
    let (addr, stats, server) = fixture(2);
    let a1 = connector_with_identity(IDENTITY_A);
    let a2 = connector_with_identity(IDENTITY_A);
    let key = session_key("localhost", addr.port(), IDENTITY_A);

    let (r1, _) = connect(&a1, addr);
    assert!(!r1, "first connection is a full handshake");
    let (r2, _) = connect(&a2, addr);
    assert!(r2, "the same identity must resume, whatever connector it arrives on");

    let recorded = wait_for(&stats, 2);
    assert!(
        !is_full_flight(&recorded[1], &recorded[0]),
        "second connection must be abbreviated: full={} B, resumed={} B",
        recorded[0].server_wrote,
        recorded[1].server_wrote
    );
    assert_eq!(session_store().keys(), vec![key.clone()]);
    assert_eq!(session_store().offers(&key), 1);

    let _ = TcpStream::connect(addr);
    server.join().expect("fixture thread joins");
}

#[test]
fn an_unnamed_identity_shares_the_default_partition() {
    // `TlsConfig::identity` defaults to `DEFAULT_IDENTITY`, and an explicitly
    // EMPTY identity normalizes to the same partition — otherwise a caller
    // that never named an identity would silently stop resuming sessions the
    // default connector harvested.
    session_store().clear();
    let (addr, stats, server) = fixture(2);
    let default_connector = TlsConnector::new(&TlsConfig {
        danger_accept_invalid_certs: true,
        ..TlsConfig::default()
    })
    .expect("default connector builds");
    let unnamed = connector_with_identity("");
    let key = session_key("localhost", addr.port(), DEFAULT_IDENTITY);

    let (r1, _) = connect(&default_connector, addr);
    assert!(!r1, "first connection is a full handshake");
    let (r2, _) = connect(&unnamed, addr);
    assert!(r2, "an empty identity is the default partition, not a new one");

    let recorded = wait_for(&stats, 2);
    assert!(
        !is_full_flight(&recorded[1], &recorded[0]),
        "second connection must be abbreviated: full={} B, resumed={} B",
        recorded[0].server_wrote,
        recorded[1].server_wrote
    );
    // Exactly one entry, spelled with the default identity.
    assert_eq!(session_store().keys(), vec![key.clone()]);
    assert!(
        session_store().session_id(&key).is_some(),
        "the session must be filed under the default identity"
    );

    let _ = TcpStream::connect(addr);
    server.join().expect("fixture thread joins");
}

#[test]
fn harvest_stamps_the_identity_onto_the_cache_key() {
    // The harvest callback reads the identity off the `SSL` ex_data slot (the
    // callback signature carries no user data), so a wrong or missing tag here
    // would silently misfile every session. Assert the key directly.
    session_store().clear();
    let (addr, _stats, server) = fixture(1);
    let connector = connector_with_identity(IDENTITY_B);

    connect(&connector, addr);

    let port = addr.port();
    let expected = session_key("localhost", port, IDENTITY_B);
    assert_eq!(
        session_store().keys(),
        vec![expected.clone()],
        "the harvested session must be filed under (origin, identity)"
    );
    assert!(session_store().session_id(&expected).is_some());
    // The same origin under a different identity has nothing.
    assert!(session_store()
        .session_id(&session_key("localhost", port, IDENTITY_A))
        .is_none());
    assert!(session_store()
        .session_id(&session_key("localhost", port, DEFAULT_IDENTITY))
        .is_none());

    let _ = TcpStream::connect(addr);
    server.join().expect("fixture thread joins");
}

#[test]
fn a_different_identity_offers_nothing_for_a_known_origin() {
    // Offer-side unit check through the real store: once an origin has a
    // session under identity A, a lookup under identity B must miss — that
    // miss is what forces B's full handshake above.
    session_store().clear();
    let (addr, _stats, server) = fixture(1);
    let a = connector_with_identity(IDENTITY_A);
    connect(&a, addr);

    let port = addr.port();
    let key_a = session_key("localhost", port, IDENTITY_A);
    let key_b = session_key("localhost", port, IDENTITY_B);
    assert!(session_store().acquire(&key_a).is_some(), "A's own session is offered");
    assert!(
        session_store().acquire(&key_b).is_none(),
        "B must never be offered A's session"
    );
    // The miss must not create an entry either.
    assert_eq!(session_store().keys(), vec![key_a]);

    let _ = TcpStream::connect(addr);
    server.join().expect("fixture thread joins");
}

#[test]
fn different_profiles_never_share_a_ticket() {
    // W390A: profile is a mandatory cache-key component. Same origin, same
    // (default) identity, different `persona_profile` — the second profile
    // must miss the first one's ticket and do a full handshake, while the
    // first profile still resumes its own.
    session_store().clear();
    let (addr, stats, server) = fixture(3);
    let connector = |profile: PersonaProfile| {
        TlsConnector::new(&TlsConfig {
            danger_accept_invalid_certs: true,
            persona_profile: profile,
            ..TlsConfig::default()
        })
        .expect("connector builds")
    };
    let win = connector(PersonaProfile::Chrome131Win11);
    let ff = connector(PersonaProfile::FirefoxLinux);

    let (r1, _) = connect(&win, addr);
    assert!(!r1, "first Chrome connection is full");
    let (r2, _) = connect(&ff, addr);
    assert!(!r2, "Firefox must NOT resume Chrome's TLS 1.3 ticket");
    let (r3, _) = connect(&win, addr);
    assert!(r3, "Chrome resumes its own ticket after Firefox's cold run");

    let recorded = wait_for(&stats, 3);
    assert!(
        !is_full_flight(&recorded[2], &recorded[0]),
        "Chrome's resumed flight must be abbreviated: full={} B resumed={} B",
        recorded[0].server_wrote,
        recorded[2].server_wrote
    );

    let _ = TcpStream::connect(addr);
    server.join().expect("fixture thread joins");
}