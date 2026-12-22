//! KYVELIX-W414A: TLS 1.3 0-RTT (early data) for idempotent GET/HEAD.
//!
//! Loopback proof against a rustls TLS 1.3 server that issues 0-RTT-capable
//! session tickets (`max_early_data_size > 0`) and reads the client's early
//! data through `ServerConnection::early_data()`:
//!
//!  * a warm GET rides the handshake flight as early data and gets its response;
//!  * a POST on the same warm ticket NEVER sends early data;
//!  * a server that declines early data (shared session store, early data
//!    disabled) triggers a transparent single retry on a fresh 1-RTT
//!    connection, with no request processed on the rejected connection;
//!  * `KYVELIX_NET_TLS_0RTT=0` disables early data while keeping 1-RTT
//!    resumption;
//!  * a different identity never shares the warm ticket/early data.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use net::{Client, ClientConfig, Request, TlsConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection};
use url::Url;

const CERT_PEM: &str = include_str!("../examples/ja3_prototype_cert.pem");
const KEY_PEM: &str = include_str!("../examples/ja3_prototype_key.pem");

const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";

#[derive(Debug, Clone, Default)]
struct Record {
    /// Early data bytes the server accepted and read before handshake end.
    early_bytes: usize,
    /// Full request bytes observed (early data and/or post-handshake app data).
    request: Vec<u8>,
    /// Whether the request arrived as early data.
    early_request: bool,
    /// Whether the server accepted early data on this connection.
    early_accepted: bool,
}

fn base_server_config() -> ServerConfig {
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
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    cfg
}

fn early_server_config() -> Arc<ServerConfig> {
    let mut cfg = base_server_config();
    cfg.max_early_data_size = 16 * 1024;
    Arc::new(cfg)
}

/// A config that shares the ticket store with `base` (so resumption works)
/// but declines early data (`max_early_data_size = 0`).
fn reject_early_config(base: &ServerConfig) -> Arc<ServerConfig> {
    let mut cfg = base_server_config();
    cfg.session_storage = Arc::clone(&base.session_storage);
    cfg.ticketer = Arc::clone(&base.ticketer);
    cfg.max_early_data_size = 0;
    Arc::new(cfg)
}

fn has_full_head(buf: &[u8]) -> bool {
    buf.windows(4).any(|w| w == b"\r\n\r\n")
}

/// Drain every buffered byte of accepted TLS 1.3 early data. rustls keeps the
/// early-data stream readable after the handshake completes, so this must run
/// after `process_new_packets()` as well as at the top of the handshake loop:
/// ClientHello + early data (or early data + client Finished) can arrive in a
/// single `read_tls`, and the handshake loop then exits before the next drain.
fn drain_early(
    conn: &mut ServerConnection,
    early: &mut Vec<u8>,
    rec: &mut Record,
    tmp: &mut [u8],
) {
    if let Some(mut ed) = conn.early_data() {
        loop {
            match ed.read(tmp) {
                Ok(0) => break,
                Ok(n) => {
                    rec.early_accepted = true;
                    early.extend_from_slice(&tmp[..n]);
                }
                Err(_) => break,
            }
        }
    }
}

/// Serve one TLS connection, capturing whether the HTTP request arrived as
/// early data and answering it with a fixed 200.
fn serve_one(mut stream: TcpStream, cfg: Arc<ServerConfig>) -> Record {
    stream.set_nodelay(true).ok();
    stream
        .set_read_timeout(Some(Duration::from_millis(250)))
        .ok();
    let mut conn = match ServerConnection::new(cfg) {
        Ok(c) => c,
        Err(_) => return Record::default(),
    };
    let mut rec = Record::default();
    let mut early = Vec::new();
    let mut tmp = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(3);

    // Drive the handshake while draining any accepted early data.
    while conn.is_handshaking() && Instant::now() < deadline {
        drain_early(&mut conn, &mut early, &mut rec, &mut tmp);
        let mut progressed = false;
        while conn.wants_write() {
            match conn.write_tls(&mut stream) {
                Ok(n) if n > 0 => progressed = true,
                _ => break,
            }
        }
        match conn.read_tls(&mut stream) {
            Ok(0) => break,
            Ok(_) => {
                if conn.process_new_packets().is_err() {
                    break;
                }
                // The handshake may have completed in this very call; drain
                // early data before the loop condition can exit.
                drain_early(&mut conn, &mut early, &mut rec, &mut tmp);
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
    // Belt: drain anything still buffered after the loop exits.
    drain_early(&mut conn, &mut early, &mut rec, &mut tmp);

    rec.early_bytes = early.len();
    if !early.is_empty() {
        rec.early_request = early.windows(4).any(|w| w == b"GET ")
            || early.windows(5).any(|w| w == b"HEAD ");
        rec.request = early;
    }

    // If no request arrived as early data, read it post-handshake.
    if rec.request.is_empty() && !conn.is_handshaking() {
        let mut req = Vec::new();
        let read_deadline = Instant::now() + Duration::from_millis(800);
        while Instant::now() < read_deadline && !has_full_head(&req) {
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
        rec.request = req;
    }

    // Answer only when a request was actually observed (a rejected 0-RTT
    // connection closes before sending one and must not get a response).
    if !rec.request.is_empty() {
        let _ = conn.writer().write_all(RESPONSE);
        let _ = conn.writer().flush();
        conn.send_close_notify();
        for _ in 0..8 {
            if !conn.wants_write() {
                break;
            }
            if conn.write_tls(&mut stream).unwrap_or(0) == 0 {
                break;
            }
        }
        // Drain the peer's close/data so dropping the socket does not send an
        // RST that could race the client's read of the response.
        let drain_deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < drain_deadline {
            match conn.read_tls(&mut stream) {
                Ok(0) => break,
                Ok(_) => {
                    let _ = conn.process_new_packets();
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    // Keep draining until the deadline: a peer that has not
                    // closed yet must not be cut off early (an early close
                    // would RST the response the client is still reading).
                    continue;
                }
                Err(_) => break,
            }
        }
    }
    rec
}

/// Bind a loopback fixture serving one connection per entry of `cfgs`.
fn fixture(
    cfgs: Vec<Arc<ServerConfig>>,
) -> (
    u16,
    Arc<Mutex<Vec<Record>>>,
    thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let records = Arc::new(Mutex::new(Vec::new()));
    let rec2 = Arc::clone(&records);
    let handle = thread::spawn(move || {
        for cfg in cfgs {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            let r = serve_one(stream, cfg);
            rec2.lock().expect("records lock").push(r);
        }
    });
    (port, records, handle)
}

fn wait_records(records: &Arc<Mutex<Vec<Record>>>, n: usize) -> Vec<Record> {
    for _ in 0..200 {
        let got = records.lock().expect("records lock").clone();
        if got.len() >= n {
            return got;
        }
        thread::sleep(Duration::from_millis(10));
    }
    records.lock().expect("records lock").clone()
}

fn client_for(_port: u16, identity: Option<&str>) -> Client {
    let mut cfg = ClientConfig::default();
    cfg.h3_enabled = false;
    cfg.tls = TlsConfig {
        danger_accept_invalid_certs: true,
        identity: identity.unwrap_or(net::tls::DEFAULT_IDENTITY).to_string(),
        ..TlsConfig::default()
    };
    Client::new(cfg).expect("client")
}

fn url_for(port: u16) -> Url {
    Url::parse(&format!("https://127.0.0.1:{port}/w414a")).expect("url")
}

fn get(client: &mut Client, port: u16) -> (u16, usize, bool) {
    let (resp, _) = client.fetch(Request::get(url_for(port))).expect("GET fetch");
    let timing = client.take_request_timings().pop().expect("hop timing");
    (resp.status, resp.body.len(), timing.tls_resumed)
}

#[test]
fn warm_get_rides_early_data_and_receives_response() {
    let cfg = early_server_config();
    let (port, records, server) = fixture(vec![Arc::clone(&cfg), cfg]);
    let mut client = client_for(port, None);

    // Cold: full handshake, ticket harvested by the response read.
    let (status, len, resumed) = get(&mut client, port);
    assert_eq!((status, len), (200, 2));
    assert!(!resumed, "cold connection is a full handshake");

    // Warm: same client, fresh connection (keep-alive socket closed by the
    // server's Connection: close) — early data must carry the GET.
    let (status, len, resumed) = get(&mut client, port);
    assert_eq!((status, len), (200, 2));
    assert!(resumed, "warm connection resumes the ticket");

    let recs = wait_records(&records, 2);
    assert_eq!(recs.len(), 2, "one TLS connection per GET");
    assert_eq!(recs[0].early_bytes, 0, "cold connection sends no early data");
    assert!(
        recs[1].early_bytes > 0 && recs[1].early_request,
        "warm GET must ride TLS 1.3 early data: {:?}",
        recs[1]
    );
    assert!(
        String::from_utf8_lossy(&recs[1].request).starts_with("GET /w414a "),
        "early data must be the HTTP request: {:?}",
        String::from_utf8_lossy(&recs[1].request)
    );
    server.join().expect("fixture joins");
}

#[test]
fn post_never_uses_early_data_on_warm_ticket() {
    let cfg = early_server_config();
    let (port, records, server) = fixture(vec![Arc::clone(&cfg), Arc::clone(&cfg), cfg]);
    let mut client = client_for(port, None);

    // Warm a 0-RTT-capable ticket with GET (server closes after each response,
    // so the POST opens a fresh TLS connection and would be the 0-RTT candidate).
    let _ = get(&mut client, port);
    let mut post = Request::get(url_for(port));
    post.method = "POST".into();
    post.body = b"side-effect".to_vec();
    let (resp, _) = client.fetch(post).expect("POST fetch");
    assert_eq!(resp.status, 200);

    // And a HEAD after the POST's fresh ticket.
    let mut head_req = Request::get(url_for(port));
    head_req.method = "HEAD".into();
    let (head, _) = client.fetch(head_req).expect("HEAD fetch");
    assert_eq!(head.status, 200);

    let recs = wait_records(&records, 3);
    assert_eq!(recs.len(), 3);
    assert!(recs[0].early_bytes == 0, "cold GET has no early data");
    assert!(
        recs[1].early_bytes == 0,
        "POST must NEVER send TLS 1.3 early data: {:?}",
        recs[1]
    );
    assert!(
        String::from_utf8_lossy(&recs[1].request).starts_with("POST /w414a "),
        "POST arrives as a normal 1-RTT request: {:?}",
        String::from_utf8_lossy(&recs[1].request)
    );
    assert!(
        recs[2].early_bytes > 0 && recs[2].early_request,
        "HEAD is idempotent and may ride early data: {:?}",
        recs[2]
    );
    server.join().expect("fixture joins");
}

#[test]
fn rejected_early_data_retries_once_as_1rtt() {
    let early_cfg = early_server_config();
    let reject_cfg = reject_early_config(&early_cfg);
    // conn 0: cold GET (issues 0-RTT-capable ticket on early_cfg)
    // conn 1: warm GET offers early data -> reject_cfg declines it, client
    //         gets SSL_ERROR_EARLY_DATA_REJECTED and closes without a request
    // conn 2: transparent retry on a fresh 1-RTT connection -> served
    let (port, records, server) = fixture(vec![early_cfg, reject_cfg.clone(), reject_cfg]);
    let mut client = client_for(port, None);

    let (status, len, _) = get(&mut client, port);
    assert_eq!((status, len), (200, 2), "cold GET");

    let (status, len, _resumed) = get(&mut client, port);
    assert_eq!(
        (status, len),
        (200, 2),
        "rejected early data must fall back transparently"
    );

    let recs = wait_records(&records, 3);
    assert_eq!(recs.len(), 3, "cold + rejected attempt + 1-RTT retry");
    assert!(
        recs[1].request.is_empty() && recs[1].early_bytes == 0,
        "rejected connection must not process the request: {:?}",
        recs[1]
    );
    assert!(
        String::from_utf8_lossy(&recs[2].request).starts_with("GET /w414a "),
        "the retry delivers the GET once: {:?}",
        String::from_utf8_lossy(&recs[2].request)
    );
    server.join().expect("fixture joins");
}

#[test]
fn kill_switch_disables_early_data_but_keeps_resumption() {
    // Serialized tests (--test-threads=1); restore the env even on panic.
    struct EnvGuard(Option<String>);
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("KYVELIX_NET_TLS_0RTT", v),
                None => std::env::remove_var("KYVELIX_NET_TLS_0RTT"),
            }
            net::reset_env_config_for_tests();
        }
    }
    let _guard = EnvGuard(std::env::var("KYVELIX_NET_TLS_0RTT").ok());
    std::env::set_var("KYVELIX_NET_TLS_0RTT", "0");
    net::reset_env_config_for_tests();

    let cfg = early_server_config();
    let (port, records, server) = fixture(vec![Arc::clone(&cfg), cfg]);
    let mut client = client_for(port, None);
    let (status, len, _) = get(&mut client, port);
    assert_eq!((status, len), (200, 2));
    let (status, len, resumed) = get(&mut client, port);
    assert_eq!((status, len), (200, 2));
    assert!(resumed, "tickets still resume without 0-RTT");

    let recs = wait_records(&records, 2);
    assert_eq!(recs[1].early_bytes, 0, "kill switch suppresses early data");
    assert!(
        String::from_utf8_lossy(&recs[1].request).starts_with("GET /w414a "),
        "request arrives as 1-RTT: {:?}",
        String::from_utf8_lossy(&recs[1].request)
    );
    server.join().expect("fixture joins");
}

#[test]
fn early_data_is_not_shared_across_identities() {
    // Named identities use the shared h2 pool by default (which never
    // enables 0-RTT); turn pooling off to exercise the exclusive 0-RTT path.
    struct EnvGuard(Option<String>);
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("KYVELIX_NET_SHARED_POOL", v),
                None => std::env::remove_var("KYVELIX_NET_SHARED_POOL"),
            }
            net::reset_env_config_for_tests();
        }
    }
    let _guard = EnvGuard(std::env::var("KYVELIX_NET_SHARED_POOL").ok());
    std::env::set_var("KYVELIX_NET_SHARED_POOL", "0");
    net::reset_env_config_for_tests();

    let cfg = early_server_config();
    let (port, records, server) = fixture(vec![Arc::clone(&cfg), Arc::clone(&cfg), cfg]);
    let mut a = client_for(port, Some("persona-a"));
    let mut b = client_for(port, Some("persona-b"));

    // A cold then warm (early data); B cold must NOT see A's ticket.
    let _ = get(&mut a, port);
    let _ = get(&mut a, port);
    let (status, len, resumed_b) = get(&mut b, port);
    assert_eq!((status, len), (200, 2));
    assert!(!resumed_b, "identity B must not resume identity A's ticket");

    let recs = wait_records(&records, 3);
    assert!(recs[1].early_bytes > 0, "A's warm GET rides early data");
    assert_eq!(
        recs[2].early_bytes, 0,
        "B's connection must not carry A's early data"
    );
    server.join().expect("fixture joins");
}
