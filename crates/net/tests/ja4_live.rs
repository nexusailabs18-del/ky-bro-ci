//! Live-path JA4 verification (M4 hard gate).
//!
//! Drives `net::TlsConnector::wrap_with_alpn` — the REAL client path the HTTP
//! client uses — against a local rustls TLS server, captures the ClientHello
//! BoringSSL actually put on the wire (via the boringssl crate's message
//! callback), and asserts its JA4 equals the Chrome 131 target (reusing the
//! boringssl crate's parser + JA4 computer). This proves the swap molded the
//! hello on the live path, not just in the standalone prototype.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use boringssl::{ja4, set_clienthello_capture, take_clienthello_capture, CapturedHello, ClientHello};
use net::{TlsConfig, TlsConnector};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

/// Self-signed certificate for `localhost` / `127.0.0.1` (test server only),
/// reused from the §16.2 prototype.
const CERT_PEM: &str = include_str!("../examples/ja3_prototype_cert.pem");
/// Matching RSA private key.
const KEY_PEM: &str = include_str!("../examples/ja3_prototype_key.pem");

/// Chrome 131 JA4 target when no SNI is sent (bare IP literal).
///
/// W778A: `d8a2da3f94cd` is Chrome 131.0.6778.204's *measured* JA4
/// (`tls.peet.ws` on that binary, same wave as our engine's) — the ALPS
/// codepoint 17613 (0x44cd) is part of the extension hash. The previous
/// `02713d6af862` was the 17513-era value (W769A).
const JA4_NO_SNI: &str = "t13i1515h2_8daaf6152771_d8a2da3f94cd";
/// Same persona with SNI present: `server_name` is counted (extension count
/// 15 -> 16).
const JA4_WITH_SNI: &str = "t13d1516h2_8daaf6152771_d8a2da3f94cd";

/// Payload echoed over the TLS connection to prove the handshake completed.
const ECHO: &[u8] = b"KYVELIX-LIVE-JA4";

fn server_config() -> ServerConfig {
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut CERT_PEM.as_bytes())
        .expect("parse certificates")
        .into_iter()
        .map(CertificateDer::from)
        .collect();
    assert!(!certs.is_empty(), "test certificate missing");
    let key_der = rustls_pemfile::pkcs8_private_keys(&mut KEY_PEM.as_bytes())
        .expect("parse private key")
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
    // Offer h2 first so the molded client negotiates h2 (Chrome's order).
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    cfg
}

/// A stream that copies everything the TLS layer reads into a shared buffer.
struct TeeStream {
    inner: TcpStream,
    sink: Arc<Mutex<Vec<u8>>>,
}

impl Read for TeeStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.sink.lock().expect("tee lock").extend_from_slice(&buf[..n]);
        }
        Ok(n)
    }
}

impl Write for TeeStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Accepts `connections` TLS connections, echoes one payload on each, and
/// closes cleanly.
fn serve(listener: TcpListener, connections: usize) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        for _ in 0..connections {
            let Ok((stream, _)) = listener.accept() else {
                continue;
            };
            let sink = Arc::new(Mutex::new(Vec::new()));
            let tee = TeeStream {
                inner: stream,
                sink: Arc::clone(&sink),
            };
            let conn = match ServerConnection::new(Arc::new(server_config())) {
                Ok(conn) => conn,
                Err(e) => {
                    eprintln!("test server: {e}");
                    continue;
                }
            };
            let mut tls = StreamOwned::new(conn, tee);
            let mut buf = [0u8; ECHO.len()];
            if tls.read_exact(&mut buf).is_err() {
                continue;
            }
            assert_eq!(buf, ECHO, "echo payload must arrive intact");
            let _ = tls.write_all(&buf);
            let _ = tls.flush();
            tls.conn.send_close_notify();
            let _ = tls.flush();
        }
    })
}

/// Pull the last ClientHello the client wrote out of the capture sink.
fn last_client_hello() -> Vec<u8> {
    let captured: Vec<CapturedHello> = take_clienthello_capture().expect("capture sink installed");
    captured
        .into_iter()
        .filter(|m| m.is_write && m.handshake_type == 1)
        .map(|m| m.bytes)
        .last()
        .expect("client must write a ClientHello")
}

/// One molded connection: handshake, capture, JA4 assert, ALPN assert, echo.
fn run_case(
    connector: &TlsConnector,
    addr: std::net::SocketAddr,
    sni: Option<&str>,
    target_ja4: &str,
) {
    // Arm the capture on THIS thread (the handshake runs here).
    set_clienthello_capture(Some(Vec::new()));

    let stream = TcpStream::connect(addr).expect("connect to test server");
    // For the no-SNI case, pass the IP literal — `wrap_with_alpn` detects it
    // and sends no `server_name` extension (what Chrome does).
    let name = sni.unwrap_or("127.0.0.1");
    let (mut tls, alpn) = connector
        .wrap_with_alpn(stream, name)
        .expect("molded TLS handshake must complete");

    let hello_bytes = last_client_hello();
    let parsed = ClientHello::parse(&hello_bytes).expect("molded ClientHello must parse");
    let ja4_str = ja4(&parsed);

    assert_eq!(ja4_str, target_ja4, "JA4 mismatch for SNI={sni:?}");
    // The server offers h2 first, so the molded client must negotiate h2.
    assert_eq!(alpn.as_deref(), Some("h2"), "negotiated ALPN for SNI={sni:?}");
    assert_eq!(tls.version(), "TLSv1.3", "negotiated version for SNI={sni:?}");

    // Prove the connection carries application data end-to-end.
    tls.write_all(ECHO).expect("write echo");
    let mut got = vec![0u8; ECHO.len()];
    tls.read_exact(&mut got).expect("read echo");
    assert_eq!(got, ECHO, "echo round-trip for SNI={sni:?}");
}

#[test]
fn live_client_hello_ja4_matches_chrome131() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let addr = listener.local_addr().expect("server address");
    let server = serve(listener, 2);

    // Danger mode: the fixture server uses a self-signed certificate.
    let cfg = TlsConfig {
        danger_accept_invalid_certs: true,
        ..TlsConfig::default()
    };
    let connector = TlsConnector::new(&cfg).expect("danger connector builds");

    // Case A — SNI present (what a real navigation sends).
    run_case(&connector, addr, Some("localhost"), JA4_WITH_SNI);
    // Case B — bare IP literal (Chrome sends no SNI).
    run_case(&connector, addr, None, JA4_NO_SNI);

    let _ = server.join();
}
