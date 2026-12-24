//! Live ClientHello capture + Chrome 131 field-by-field diff (M4).
//!
//! Puts the REAL client TLS path (`net::TlsConnector`) on the wire, captures
//! the ClientHello BoringSSL actually wrote (plus any alert the peer answered
//! with), and diffs every JA3/JA4-relevant field against the pinned
//! Chrome-for-Testing 131.0.6778.33 golden capture (`boringssl::golden`).
//!
//! Usage:
//!   cargo run -p net --example hello_capture -- --local
//!   cargo run -p net --example hello_capture -- --host example.com
//!   cargo run -p net --example hello_capture -- --host example.com:443

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use boringssl::{
    chrome131_golden_bytes, chrome131_golden_hello, hex_encode, is_grease, ja3, ja4,
    set_clienthello_capture, take_clienthello_capture, CapturedHello, ClientHello, CHROME_131_JA4,
    CHROME_131_JA4_WITH_SNI,
};
use net::{TlsConfig, TlsConnector};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

/// Self-signed certificate for `localhost` / `127.0.0.1` (test server only).
const CERT_PEM: &str = include_str!("ja3_prototype_cert.pem");
/// Matching RSA private key.
const KEY_PEM: &str = include_str!("ja3_prototype_key.pem");

const ECHO: &[u8] = b"KYVELIX-HELLO-CAPTURE";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut mode_local = false;
    let mut host: Option<String> = None;
    let mut insecure = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--local" => mode_local = true,
            "--insecure" => insecure = true,
            "--host" => {
                i += 1;
                host = args.get(i).cloned();
            }
            other => host = Some(other.to_string()),
        }
        i += 1;
    }

    if mode_local {
        run_local();
    } else if let Some(host) = host {
        run_live(&host, insecure);
    } else {
        eprintln!("usage: hello_capture --local | --host <hostname>[:port] [--insecure]");
        std::process::exit(2);
    }
}

// ---------------------------------------------------------------------------
// Local mode: mold against a local rustls server (deterministic, no network).
// ---------------------------------------------------------------------------

fn run_local() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let addr = listener.local_addr().expect("server address");
    let server = thread::spawn(move || serve(listener));

    let cfg = TlsConfig {
        danger_accept_invalid_certs: true,
        ..TlsConfig::default()
    };
    let connector = TlsConnector::new(&cfg).expect("danger connector builds");

    set_clienthello_capture(Some(Vec::new()));
    let stream = TcpStream::connect(addr).expect("connect to test server");
    let (mut tls, alpn) = connector
        .wrap_with_alpn(stream, "localhost")
        .expect("molded TLS handshake must complete");
    let hello_bytes = last_client_hello();
    println!("== local molded ClientHello (SNI=localhost) ==");
    let mut diffs = report(&hello_bytes, true);
    println!("negotiated: {} / {} / alpn={:?}", tls.version(), tls.cipher(), alpn);
    tls.write_all(ECHO).expect("write echo");
    let mut got = vec![0u8; ECHO.len()];
    tls.read_exact(&mut got).expect("read echo");
    assert_eq!(got, ECHO);
    let _ = server.join();
    // SNI is expected (the golden capture has none), so it is not a diff.
    diffs.retain(|d| !d.contains("server_name"));
    println!("\nDIFFS vs Chrome 131 golden (excluding expected SNI): {}", diffs.len());
    for d in &diffs {
        println!("  - {d}");
    }
    if !diffs.is_empty() {
        std::process::exit(1);
    }
    println!("ALL FIELDS MATCH");
}

/// A raw TCP proxy to the real host that tees both directions, so we can see
/// the exact ClientHello record our engine writes and the exact bytes (alert
/// or silence) the peer answers with.
fn spawn_logging_proxy(host: &str, port: u16) -> (std::net::SocketAddr, Arc<Mutex<Vec<u8>>>, Arc<Mutex<Vec<u8>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
    let addr = listener.local_addr().expect("proxy address");
    let upstream = format!("{host}:{port}");
    let read_log = Arc::new(Mutex::new(Vec::new()));
    let write_log = Arc::new(Mutex::new(Vec::new()));
    let (rl, wl) = (Arc::clone(&read_log), Arc::clone(&write_log));
    thread::spawn(move || {
        let Ok((client, _)) = listener.accept() else { return };
        let Ok(server) = TcpStream::connect(upstream) else { return };
        let _ = client.set_nodelay(true);
        let _ = server.set_nodelay(true);
        // client -> server (our ClientHello)
        let wl2 = Arc::clone(&wl);
        let client_for_s2c = client.try_clone().expect("clone client");
        let (client_read, server_write) = (client, server.try_clone().expect("clone upstream"));
        let c2s = thread::spawn(move || {
            let (mut from, mut to) = (client_read, server_write);
            let mut buf = [0u8; 16384];
            loop {
                match from.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        wl2.lock().expect("tee lock").extend_from_slice(&buf[..n]);
                        if to.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                }
            }
            let _ = to.shutdown(std::net::Shutdown::Write);
        });
        // server -> client (ServerHello / alert / silence)
        let s2c = thread::spawn(move || {
            let (mut from, mut to) = (server, client_for_s2c);
            let mut buf = [0u8; 16384];
            loop {
                match from.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        rl.lock().expect("tee lock").extend_from_slice(&buf[..n]);
                        if to.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                }
            }
            let _ = to.shutdown(std::net::Shutdown::Write);
        });
        let _ = c2s.join();
        let _ = s2c.join();
    });
    (addr, read_log, write_log)
}

/// Accepts one TLS connection, echoes one payload, closes cleanly.
fn serve(listener: TcpListener) {
    let Ok((stream, _)) = listener.accept() else { return };
    let conn = match ServerConnection::new(Arc::new(server_config())) {
        Ok(conn) => conn,
        Err(e) => {
            eprintln!("test server: {e}");
            return;
        }
    };
    let mut tls = StreamOwned::new(conn, stream);
    let mut buf = [0u8; ECHO.len()];
    if tls.read_exact(&mut buf).is_err() {
        return;
    }
    let _ = tls.write_all(&buf);
    let _ = tls.flush();
    tls.conn.send_close_notify();
    let _ = tls.flush();
}

fn server_config() -> ServerConfig {
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut CERT_PEM.as_bytes())
        .expect("parse certificates")
        .into_iter()
        .map(CertificateDer::from)
        .collect();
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
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    cfg
}

// ---------------------------------------------------------------------------
// Live mode: the production connector against a real host.
// ---------------------------------------------------------------------------

fn run_live(hostport: &str, insecure: bool) {
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h.to_string(), p.parse().unwrap()),
        _ => (hostport.to_string(), 443),
    };
    println!("== live capture: {host}:{port} (production connector, Chrome131Win11, insecure={insecure}) ==");

    let cfg = TlsConfig {
        danger_accept_invalid_certs: insecure,
        ..TlsConfig::default()
    };
    let connector = TlsConnector::new(&cfg).expect("connector builds");
    set_clienthello_capture(Some(Vec::new()));

    // Route through a local logging proxy so we see the exact record bytes on
    // the wire in both directions (the capture hook only sees handshake
    // messages, not the record headers or a silent drop).
    let (proxy_addr, read_log, write_log) = spawn_logging_proxy(&host, port);
    let stream = match TcpStream::connect_timeout(&proxy_addr, Duration::from_secs(10)) {
        Ok(s) => s,
        Err(e) => {
            println!("TCP connect to proxy failed: {e}");
            std::process::exit(3);
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));

    let result = connector.wrap_with_alpn(stream, &host);
    let captured = take_clienthello_capture().unwrap_or_default();
    let hello_bytes: Vec<u8> = captured
        .iter()
        .filter(|m| m.is_write && m.handshake_type == 1)
        .map(|m| m.bytes.clone())
        .last()
        .unwrap_or_default();

    // Ground truth: the exact bytes we put on the wire (record header included)
    // and everything the peer sent back.
    let written = write_log.lock().expect("tee lock").clone();
    let read = read_log.lock().expect("tee lock").clone();
    println!("wire: wrote {} bytes, read {} bytes", written.len(), read.len());
    if written.len() >= 5 {
        println!(
            "wire: first record type=0x{:02x} version=0x{:04x} len={}",
            written[0],
            u16::from_be_bytes([written[1], written[2]]),
            u16::from_be_bytes([written[3], written[4]])
        );
    }
    if read.is_empty() {
        println!("wire: peer sent NOTHING back (connection dropped without an alert)");
    } else {
        let shown = read.len().min(96);
        println!("wire: peer response (first {shown} of {} bytes): {}", read.len(), hex_encode(&read[..shown]));
        if let Ok(path) = std::env::var("HELLO_CAPTURE_DUMP") {
            let _ = std::fs::write(format!("{path}.server.bin"), &read);
            let _ = std::fs::write(format!("{path}.client.bin"), &written);
            println!("wire: dumped to {path}.server.bin / {path}.client.bin");
        }
    }

    // Report every alert the peer sent (this is what rejected us).
    let alerts: Vec<&CapturedHello> = captured
        .iter()
        .filter(|m| m.content_type == 21 && !m.is_write)
        .collect();
    if alerts.is_empty() {
        println!("alerts received: none");
    } else {
        for a in &alerts {
            println!("alert received: {}", a.alert_name().unwrap_or_default());
        }
    }

    match result {
        Ok((mut tls, alpn)) => {
            println!("HANDSHAKE OK: {} / {} / alpn={:?}", tls.version(), tls.cipher(), alpn);
            if hello_bytes.is_empty() {
                println!("no ClientHello captured");
                std::process::exit(4);
            }
            let diffs = report(&hello_bytes, true);
            println!("DIFFS vs Chrome 131 golden (excluding expected SNI): {}", diffs.len());
            for d in &diffs {
                println!("  - {d}");
            }
            // Prove the connection carries data.
            let req = format!(
                "HEAD / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nUser-Agent: Mozilla/5.0\r\n\r\n"
            );
            let _ = tls.write_all(req.as_bytes());
            let mut resp = vec![0u8; 256];
            let n = tls.read(&mut resp).unwrap_or(0);
            println!("first response bytes: {}", String::from_utf8_lossy(&resp[..n.min(64)]));
        }
        Err(e) => {
            println!("HANDSHAKE FAILED: {e}");
            if hello_bytes.is_empty() {
                println!("no ClientHello captured");
                std::process::exit(4);
            }
            let diffs = report(&hello_bytes, true);
            println!("DIFFS vs Chrome 131 golden (excluding expected SNI): {}", diffs.len());
            for d in &diffs {
                println!("  - {d}");
            }
            std::process::exit(5);
        }
    }
}

/// The last ClientHello we wrote, from the thread-local capture sink.
fn last_client_hello() -> Vec<u8> {
    take_clienthello_capture()
        .unwrap_or_default()
        .into_iter()
        .filter(|m| m.is_write && m.handshake_type == 1)
        .map(|m| m.bytes)
        .last()
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Diff
// ---------------------------------------------------------------------------

/// Prints the full field dump of `hello` and returns the list of differences
/// against the Chrome 131 golden. `sni_expected` marks that a `server_name`
/// extension is intentional (the golden capture went to a bare IP).
fn report(hello_bytes: &[u8], sni_expected: bool) -> Vec<String> {
    let hello = ClientHello::parse(hello_bytes).expect("captured ClientHello must parse");
    let golden = chrome131_golden_hello();
    let (ja3_string, ja3_md5) = ja3(&hello);
    let ja4_str = ja4(&hello);
    let target_ja4 = if sni_expected {
        CHROME_131_JA4_WITH_SNI
    } else {
        CHROME_131_JA4
    };

    println!("  ClientHello bytes : {} (golden {})", hello_bytes.len(), chrome131_golden_bytes().len());
    println!("  client_version    : {:04x} (golden {:04x})", hello.client_version, golden.client_version);
    println!("  session_id        : {} bytes (golden {})", hello.session_id.len(), golden.session_id.len());
    println!("  cipher_suites     : {:04x?}", hello.cipher_suites);
    println!("    golden          : {:04x?}", golden.cipher_suites);
    println!("  compression       : {:?} (golden {:?})", hello.compression_methods, golden.compression_methods);
    println!("  extensions ({}):", hello.extensions.len());
    for ext in &hello.extensions {
        let data = if ext.data.len() > 48 {
            format!("{}… ({} bytes)", hex_encode(&ext.data[..48]), ext.data.len())
        } else {
            hex_encode(&ext.data)
        };
        println!("    0x{:04x} {:<22} len={:<5} {}", ext.ext_type, ext.name(), ext.data.len(), data);
    }
    println!("  supported_groups  : {:04x?} (golden {:04x?})", hello.supported_groups(), golden.supported_groups());
    println!("  signature_algs    : {:04x?}", hello.signature_algorithms());
    println!("    golden          : {:04x?}", golden.signature_algorithms());
    println!("  ALPN              : {:?} (golden {:?})", hello.alpn(), golden.alpn());
    println!("  supported_versions: {:04x?} (golden {:04x?})", hello.supported_versions(), golden.supported_versions());
    println!("  key_share groups  : {:04x?} (golden {:04x?})", hello.key_share_groups(), golden.key_share_groups());
    println!("  psk_kex_modes     : {:?} (golden {:?})", hello.psk_key_exchange_modes(), golden.psk_key_exchange_modes());
    println!("  cert_compression  : {:?} (golden {:?})", hello.cert_compression_algorithms(), golden.cert_compression_algorithms());
    println!("  ec_point_formats  : {:?} (golden {:?})", hello.ec_point_formats(), golden.ec_point_formats());
    println!("  SNI               : {:?}", hello.server_names());
    println!("  JA3 string        : {ja3_string}");
    println!("  JA3 md5           : {ja3_md5}");
    println!("  JA4               : {ja4_str}  (target {target_ja4}) -> {}",
        if ja4_str == target_ja4 { "MATCH" } else { "MISMATCH" });

    diff_fields(&hello, &golden, sni_expected)
}

/// Field-by-field comparison against the golden. Order-insensitive where
/// Chrome itself randomizes (the extension list); order-sensitive everywhere
/// else (ciphers, groups, sigalgs — Chrome keeps those stable).
fn diff_fields(hello: &ClientHello, golden: &ClientHello, sni_expected: bool) -> Vec<String> {
    let mut d = Vec::new();
    if hello.client_version != golden.client_version {
        d.push(format!("client_version {:04x} != {:04x}", hello.client_version, golden.client_version));
    }
    if hello.session_id.len() != golden.session_id.len() {
        d.push(format!("session_id len {} != {}", hello.session_id.len(), golden.session_id.len()));
    }
    if hello.cipher_suites != golden.cipher_suites {
        d.push(format!("cipher_suites {:04x?} != {:04x?}", hello.cipher_suites, golden.cipher_suites));
    }
    if hello.compression_methods != golden.compression_methods {
        d.push(format!("compression {:?} != {:?}", hello.compression_methods, golden.compression_methods));
    }

    // Extension SET (Chrome 131 randomizes the order per connection).
    let strip = |vals: Vec<u16>| -> Vec<u16> {
        let mut v: Vec<u16> = vals.into_iter().filter(|x| !is_grease(*x)).collect();
        v.sort_unstable();
        v
    };
    let ours = strip(hello.extensions.iter().map(|e| e.ext_type).collect());
    let theirs = strip(golden.extensions.iter().map(|e| e.ext_type).collect());
    let mut expected = theirs.clone();
    if sni_expected && !expected.contains(&0) {
        expected.push(0);
        expected.sort_unstable();
    }
    if ours != expected {
        let missing: Vec<u16> = expected.iter().copied().filter(|x| !ours.contains(x)).collect();
        let extra: Vec<u16> = ours.iter().copied().filter(|x| !expected.contains(x)).collect();
        d.push(format!(
            "extension set differs: missing={missing:04x?} extra={extra:04x?} (ours {ours:04x?}, expected {expected:04x?})"
        ));
    }
    // GREASE extension count (Chrome sends exactly two).
    let grease_exts = hello.extensions.iter().filter(|e| is_grease(e.ext_type)).count();
    if grease_exts != 2 {
        d.push(format!("GREASE extension count {grease_exts} != 2"));
    }

    if hello.supported_groups() != golden.supported_groups() {
        d.push(format!("supported_groups {:04x?} != {:04x?}", hello.supported_groups(), golden.supported_groups()));
    }
    if hello.signature_algorithms() != golden.signature_algorithms() {
        d.push(format!("signature_algorithms {:04x?} != {:04x?}", hello.signature_algorithms(), golden.signature_algorithms()));
    }
    if hello.alpn() != golden.alpn() {
        d.push(format!("ALPN {:?} != {:?}", hello.alpn(), golden.alpn()));
    }
    if hello.supported_versions() != golden.supported_versions() {
        d.push(format!("supported_versions {:04x?} != {:04x?}", hello.supported_versions(), golden.supported_versions()));
    }
    if hello.key_share_groups() != golden.key_share_groups() {
        d.push(format!("key_share groups {:04x?} != {:04x?}", hello.key_share_groups(), golden.key_share_groups()));
    }
    if hello.psk_key_exchange_modes() != golden.psk_key_exchange_modes() {
        d.push(format!("psk_kex_modes {:?} != {:?}", hello.psk_key_exchange_modes(), golden.psk_key_exchange_modes()));
    }
    if hello.cert_compression_algorithms() != golden.cert_compression_algorithms() {
        d.push(format!(
            "cert_compression {:?} != {:?}",
            hello.cert_compression_algorithms(),
            golden.cert_compression_algorithms()
        ));
    }
    if hello.ec_point_formats() != golden.ec_point_formats() {
        d.push(format!("ec_point_formats {:?} != {:?}", hello.ec_point_formats(), golden.ec_point_formats()));
    }

    // Extension payloads that WAFs fingerprint byte-for-byte.
    for (ext_type, label) in [
        (17613u16, "ALPS"),
        (65037, "ECH"),
        (5, "status_request"),
        (16, "ALPN"),
        (43, "supported_versions"),
        (45, "psk_key_exchange_modes"),
        (27, "compress_certificate"),
        (11, "ec_point_formats"),
        (10, "supported_groups"),
        (13, "signature_algorithms"),
        (65281, "renegotiation_info"),
        (23, "extended_master_secret"),
        (35, "session_ticket"),
        (18, "signed_certificate_timestamp"),
    ] {
        let ours = hello.extension(ext_type).map(|e| e.data.clone());
        let theirs = golden.extension(ext_type).map(|e| e.data.clone());
        if ours != theirs {
            d.push(format!(
                "{label} (0x{ext_type:04x}) data {} != {}",
                ours.as_ref()
                    .map(|b| hex_encode(b))
                    .unwrap_or_else(|| "<absent>".into()),
                theirs
                    .as_ref()
                    .map(|b| hex_encode(b))
                    .unwrap_or_else(|| "<absent>".into())
            ));
        }
    }
    d
}