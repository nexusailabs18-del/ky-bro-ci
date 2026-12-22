//! §16.2 prototype — can BoringSSL deliver a **molded** JA3/JA4 ClientHello?
//!
//! This example is standalone: it links the vendored BoringSSL directly and
//! leaves every rustls client path in `src/` untouched. It
//!
//! 1. starts a minimal TLS echo server (rustls, self-signed) inside this binary,
//! 2. connects to it with a BoringSSL client molded to the Chrome 131 persona
//!    (`boringssl::CHROME_131` — cipher order, GREASE, groups, signature
//!    algorithms, ALPN, ALPS, ECH GREASE, OCSP/SCT, compressed certificates),
//! 3. captures the resulting ClientHello **twice** — once through BoringSSL's
//!    `SSL_CTX_set_msg_callback` (client side) and once through a tee on the
//!    server's socket (what the server actually sees) — and asserts they are
//!    byte-identical,
//! 4. computes JA3 (md5) + JA4 and asserts them against the values captured
//!    from the real pinned Chrome-for-Testing 131.0.6778.33 build.
//!
//! Run: `cargo run -p net --example ja3_prototype`

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;

use boringssl::{
    ja3, ja4, set_clienthello_capture, take_clienthello_capture, ClientHello, Connection, Context,
    CHROME_131,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{Connection as RustlsConnection, ServerConfig, ServerConnection, StreamOwned};

/// Self-signed certificate for `localhost` / `127.0.0.1` (test server only).
const CERT_PEM: &str = include_str!("ja3_prototype_cert.pem");
/// Matching RSA private key.
const KEY_PEM: &str = include_str!("ja3_prototype_key.pem");

/// Payload echoed over the TLS connection to prove the handshake completed.
const ECHO_PAYLOAD: &[u8] = b"KYVELIX-JA3-JA4-PROTOTYPE";

/// JA4 of the real Chrome 131 capture when no SNI is sent (bare IP literal).
const CHROME_131_JA4_NO_SNI: &str = "t13i1515h2_8daaf6152771_d8a2da3f94cd";
/// Same persona with SNI present: `server_name` is counted (but not hashed),
/// so the extension count goes 15 -> 16.
const CHROME_131_JA4_WITH_SNI: &str = "t13d1516h2_8daaf6152771_d8a2da3f94cd";

fn main() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let addr = listener.local_addr().expect("server address");
    let (tx, rx) = mpsc::channel();

    let server = thread::spawn(move || serve(listener, tx, 2));

    println!("== KYVELIX JA3/JA4 molding prototype (readme §16.2) ==");
    println!("persona            : {}", CHROME_131.name);
    println!("test server        : {addr}");
    println!();

    // Case A — connect to the IP literal, exactly like the captured reference
    // (Chrome sends no SNI for a bare IP).
    let report = run_case(addr, None, CHROME_131_JA4_NO_SNI);
    // Case B — same persona with SNI, which is what a real navigation sends.
    let report_sni = run_case(addr, Some("localhost"), CHROME_131_JA4_WITH_SNI);

    let server_records: Vec<Vec<Vec<u8>>> =
        (0..2).map(|_| rx.recv().expect("server result")).collect();
    let _ = server.join();

    println!();
    println!("== server-side capture ==");
    println!(
        "handshake records seen by the server : {:?}",
        server_records
            .iter()
            .map(|r| r.iter().map(Vec::len).collect::<Vec<_>>())
            .collect::<Vec<_>>()
    );
    let seen_a = server_records[0].last().expect("server saw a ClientHello");
    let seen_b = server_records[1].last().expect("server saw a ClientHello");
    println!(
        "server saw exactly what we wrote     : {}",
        *seen_a == report.client_hello && *seen_b == report_sni.client_hello
    );

    println!();
    println!("== verdict ==");
    println!(
        "molded JA4 (no SNI)   : {}  target {}  -> {}",
        report.ja4,
        CHROME_131_JA4_NO_SNI,
        if report.ja4 == CHROME_131_JA4_NO_SNI {
            "MATCH"
        } else {
            "MISMATCH"
        }
    );
    println!(
        "molded JA4 (SNI)      : {}  target {}  -> {}",
        report_sni.ja4,
        CHROME_131_JA4_WITH_SNI,
        if report_sni.ja4 == CHROME_131_JA4_WITH_SNI {
            "MATCH"
        } else {
            "MISMATCH"
        }
    );
    println!(
        "JA3 components equal  : {} (JA3 md5 differs by design — Chrome 131",
        report.components_match
    );
    println!("                       randomizes extension order per connection)");

    assert_eq!(report.ja4, CHROME_131_JA4_NO_SNI, "JA4 without SNI");
    assert_eq!(report_sni.ja4, CHROME_131_JA4_WITH_SNI, "JA4 with SNI");
    assert_eq!(
        seen_a, &report.client_hello,
        "server must see exactly the bytes the client wrote"
    );
    assert_eq!(seen_b, &report_sni.client_hello);
    assert!(
        report.components_match && report_sni.components_match,
        "JA3 components must match the Chrome 131 reference (ciphers/groups/sigalgs/exts/alpn/compressed-cert/psk/ec-point-formats/version — Chrome 131 randomizes extension ORDER per connection, so only the SET is compared)"
    );
    assert_eq!(report.version, "TLSv1.3");
    assert_eq!(report.cipher, "TLS_AES_128_GCM_SHA256");
    assert_eq!(report.echo, ECHO_PAYLOAD, "TLS connection must carry data");
    println!();
    println!("ALL ASSERTIONS PASSED");
}

/// One molded connection + its fingerprints.
struct CaseReport {
    client_hello: Vec<u8>,
    ja4: String,
    components_match: bool,
    version: String,
    cipher: String,
    echo: Vec<u8>,
}

fn run_case(addr: std::net::SocketAddr, sni: Option<&str>, target_ja4: &str) -> CaseReport {
    println!("== case: SNI = {} ==", sni.unwrap_or("<none>"));

    let ctx = Context::new(&CHROME_131).expect("BoringSSL context must build");
    // The local test server uses a self-signed certificate (danger mode).
    ctx.accept_any_certificate();
    let stream = TcpStream::connect(addr).expect("connect to test server");
    set_clienthello_capture(Some(Vec::new()));
    let mut conn = Connection::connect(&ctx, stream, sni, &CHROME_131, None, None, None, None)
        .expect("TLS handshake");

    // The handshake is done; pull the ClientHello back out of the callback.
    let captured = take_clienthello_capture().expect("capture sink");
    // The last ClientHello we wrote is the one that went on the wire: with ECH
    // GREASE enabled BoringSSL may build a ClientHelloInner first, and a
    // HelloRetryRequest makes the client send a second one.
    let hellos: Vec<Vec<u8>> = captured
        .iter()
        .filter(|m| m.is_write && m.handshake_type == 1)
        .map(|m| m.bytes.clone())
        .collect();
    println!("  ClientHellos written : {} ({:?})", hellos.len(), hellos.iter().map(Vec::len).collect::<Vec<_>>());
    let client_hello = hellos.last().expect("client must write a ClientHello").clone();

    let parsed = ClientHello::parse(&client_hello).expect("molded ClientHello must parse");
    let (ja3_string, ja3_md5) = ja3(&parsed);
    let ja4 = ja4(&parsed);

    println!("  ClientHello bytes  : {}", client_hello.len());
    println!("  cipher suites      : {:04x?}", parsed.cipher_suites);
    println!("  extensions (order) :");
    for ext in &parsed.extensions {
        println!(
            "      {:04x}  {:<38} ({} bytes) {}",
            ext.ext_type,
            ext.name(),
            ext.data.len(),
            if ext.data.len() > 32 {
                format!("{}…", hex(&ext.data[..32]))
            } else {
                hex(&ext.data)
            }
        );
    }
    println!("  supported_groups   : {:04x?}", parsed.supported_groups());
    println!("  key_share groups   : {:04x?}", parsed.key_share_groups());
    println!("  signature_algs     : {:04x?}", parsed.signature_algorithms());
    println!("  ALPN               : {:?}", parsed.alpn());
    println!("  supported_versions : {:04x?}", parsed.supported_versions());
    println!("  cert compression   : {:?}", parsed.cert_compression_algorithms());
    println!("  psk_kex_modes      : {:?}", parsed.psk_key_exchange_modes());
    println!("  ec_point_formats   : {:?}", parsed.ec_point_formats());
    println!("  JA3 string         : {ja3_string}");
    println!("  JA3 md5            : {ja3_md5}");
    println!("  JA4                : {ja4}   (target {target_ja4})");
    println!("  negotiated         : {} / {}", conn.version(), conn.cipher());

    let echo = conn.echo(ECHO_PAYLOAD).expect("echo round-trip");
    println!("  echo round-trip    : {:?}", String::from_utf8_lossy(&echo));
    println!();

    CaseReport {
        components_match: chrome131_components(&parsed),
        client_hello,
        ja4,
        version: conn.version(),
        cipher: conn.cipher(),
        echo,
    }
}

/// Lowercase hex, for diagnostics.
fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// The Chrome 131 reference values, transcribed from the live capture
/// (`third_party/boringssl/tests/chrome131_golden.rs`).
fn chrome131_components(hello: &ClientHello) -> bool {
    let strip = |values: Vec<u16>| -> Vec<u16> {
        values.into_iter().filter(|v| !boringssl::is_grease(*v)).collect()
    };
    let ciphers = strip(hello.cipher_suites.clone());
    let groups = strip(hello.supported_groups());
    eprintln!("[ja3-diag] psk={:?} ecpf={:?} maxver={:?} alpn={:?}",
        hello.psk_key_exchange_modes(), hello.ec_point_formats(),
        hello.max_supported_version(), hello.alpn());
    let sigalgs = strip(hello.signature_algorithms());
    let mut exts: Vec<u16> = strip(hello.extensions.iter().map(|e| e.ext_type).collect());
    exts.sort_unstable();
    // `server_name` is only there when SNI was sent. `65281` (0xff01,
    // renegotiation_info) IS in the Chrome 131 golden capture — see
    // `third_party/boringssl/tests/chrome131_golden.rs`.
    let mut expected_exts: Vec<u16> =
        vec![5, 10, 11, 13, 16, 18, 23, 27, 35, 43, 45, 51, 17613, 65037, 65281];
    if !hello.server_names().is_empty() {
        expected_exts.push(0);
    }
    expected_exts.sort_unstable();

    ciphers
        == vec![
            0x1301, 0x1302, 0x1303, 0xc02b, 0xc02f, 0xc02c, 0xc030, 0xcca9, 0xcca8, 0xc013, 0xc014,
            0x009c, 0x009d, 0x002f, 0x0035,
        ]
        && groups == vec![0x11ec, 0x001d, 0x0017, 0x0018]
        && sigalgs == vec![0x0403, 0x0804, 0x0401, 0x0503, 0x0805, 0x0501, 0x0806, 0x0601]
        && exts == expected_exts
        && hello.alpn() == vec!["h2", "http/1.1"]
        // BoringSSL writes the algorithm ids as u16 where RFC 8874 (and Chrome)
        // use u8, so compare the raw body: `02 0002` == one brotli entry.
        && hello.extension(27).map(|e| e.data.clone()) == Some(vec![0x02, 0x00, 0x02])
        && hello.psk_key_exchange_modes() == vec![1]
        && hello.ec_point_formats() == vec![0]
        && hello.max_supported_version() == Some(0x0304)
}

// ---------------------------------------------------------------------------
// Test server
// ---------------------------------------------------------------------------

/// A stream that copies everything the TLS layer reads into a shared buffer, so
/// the server side can report the ClientHello bytes it actually received.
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

fn server_config() -> ServerConfig {
    let certs: Vec<CertificateDer<'static>> =
        rustls_pemfile::certs(&mut CERT_PEM.as_bytes())
            .expect("parse certificates")
            .into_iter()
            .map(CertificateDer::from)
            .collect();
    assert!(!certs.is_empty(), "test certificate missing");
    // rustls-pemfile 1.x hands back raw DER; the key is PKCS#8 (`BEGIN PRIVATE
    // KEY`).
    let key_der = rustls_pemfile::pkcs8_private_keys(&mut KEY_PEM.as_bytes())
        .expect("parse private key")
        .into_iter()
        .next()
        .expect("private key present");
    let key: PrivateKeyDer<'static> = PrivateKeyDer::Pkcs8(key_der.into());

    // Pin the ring provider explicitly: the workspace enables both ring and
    // aws-lc-rs transitively, so automatic detection is ambiguous.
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

/// Accepts `connections` TLS connections, completes each handshake, echoes one
/// payload, and reports every handshake record each peer put on the wire.
fn serve(listener: TcpListener, tx: mpsc::Sender<Vec<Vec<u8>>>, connections: usize) {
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

        let mut buf = [0u8; ECHO_PAYLOAD.len()];
        if tls.read_exact(&mut buf).is_err() {
            eprintln!("test server: client hung up before echoing");
            continue;
        }
        assert_eq!(buf, ECHO_PAYLOAD, "echo payload must arrive intact");
        let _ = tls.write_all(&buf);
        let _ = tls.flush();
        // Close cleanly so the client's SSL_shutdown does not hang.
        tls.conn.send_close_notify();
        let _ = tls.flush();

        let captured = sink.lock().expect("tee lock").clone();
        let _ = tx.send(handshake_records(&captured));
    }
}

/// Splits a byte stream into its handshake records (header stripped).
///
/// Stops at the first non-handshake record: after the handshake the client also
/// sends a TLS 1.3 compatibility ChangeCipherSpec, which is not interesting
/// here.
fn handshake_records(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while bytes.len() >= at + 5 {
        if bytes[at] != 22 {
            break;
        }
        let len = u16::from_be_bytes([bytes[at + 3], bytes[at + 4]]) as usize;
        assert!(bytes.len() >= at + 5 + len, "truncated handshake record");
        out.push(bytes[at + 5..at + 5 + len].to_vec());
        at += 5 + len;
    }
    assert!(!out.is_empty(), "no TLS record captured");
    out
}

/// Keeps `rustls::Connection` in scope for the type import above.
const _: fn() -> Option<RustlsConnection> = || None;
