//! KYVELIX-W137A: connection-pool reuse, eviction and stale-retry proofs.
//!
//! Every test drives the REAL `net::Client` fetch path against a loopback
//! fixture server that counts accepted TCP connections, so "did the client
//! reuse the socket?" is answered by the server's accept counter — exactly
//! what Chrome does (6 idle h1 sockets per origin, 1 multiplexed h2 socket).
//!
//! Coverage:
//!  1. `h1_keepalive_pool_reuses_one_tcp_connection` — 5 sequential GETs →
//!     ONE accept (keep-alive reuse).
//!  2. `h1_close_header_evicts_pooled_connection` — `Connection: close` on
//!     every response → 5 accepts, nothing retained in the pool.
//!  3. `h1_stale_conn_retry_opens_and_pools_a_fresh_connection` — the server
//!     closes the first socket after its first response; the next request
//!     transparently retries on a fresh connection, and THAT connection is
//!     pooled for the third request (the W137A fix — the retry used to drop
//!     the fresh socket).
//!  4. `h1_post_on_stale_conn_is_not_retried` — a non-idempotent request on
//!     a dead pooled socket surfaces the error instead of being re-issued.
//!  5. `h2_pool_reuses_one_tcp_connection` — 5 sequential GETs over the
//!     negotiated h2 path → ONE accept, 5 streams on the one socket.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, Shutdown};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use net::h2::frames::{Frame, FrameHeader, FramePayload, FrameType, Setting, SettingId, flags};
use net::h2::hpack::{Decoder, Encoder};
use net::{Client, ClientConfig, NetError, Request, TlsConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use url::Url;

/// Self-signed certificate for the fixture TLS server (shared with the other
/// live tests in this crate).
const CERT_PEM: &str = include_str!("../examples/ja3_prototype_cert.pem");
const KEY_PEM: &str = include_str!("../examples/ja3_prototype_key.pem");

/// Body the fixture h2 server returns.
const H2_BODY: &[u8] = b"KYVELIX-POOL-H2-OK";

/// How long the fixture servers block on a read before giving up (so a server
/// thread can never outlive its test).
const IO_TIMEOUT: Duration = Duration::from_secs(3);

// ---------------------------------------------------------------------------
// HTTP/1.1 fixture server
// ---------------------------------------------------------------------------

/// What the loopback h1 fixture does with each connection.
#[derive(Clone, Copy, PartialEq, Eq)]
enum H1Mode {
    /// Keep-alive on every response (Chrome-parity default).
    KeepAlive,
    /// Every response carries `Connection: close` (the server evicts).
    CloseHeader,
    /// The FIRST connection answers its first request with a KEEP-ALIVE
    /// response (so the client pools it) and is then shut down by the server
    /// while it sits idle — the real "server closed my pooled socket" case.
    /// Later connections behave like [`H1Mode::KeepAlive`].
    StaleFirstConn,
}

/// Serve up to `max_accepts` TCP connections, counting every accept.
///
/// The bound is `expected_real_accepts + 1`: the test connects one final
/// "wakeup" socket after its assertions so the accept loop can end and the
/// thread stays joinable (the wakeup accept happens after the assertions, so
/// it never disturbs the counted value).
fn h1_server(
    listener: TcpListener,
    accepts: Arc<AtomicUsize>,
    mode: H1Mode,
    max_accepts: usize,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut conn_index = 0usize;
        for _ in 0..max_accepts {
            let Ok((mut stream, _)) = listener.accept() else { break };
            accepts.fetch_add(1, Ordering::SeqCst);
            conn_index += 1;
            stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
            let mut buf: Vec<u8> = Vec::new();
            let mut served = 0usize;
            loop {
                if read_request(&mut stream, &mut buf).is_none() {
                    break;
                }
                served += 1;
                // `Connection: close` only in CloseHeader mode: the response
                // itself tells the client not to pool the socket.
                let close = mode == H1Mode::CloseHeader;
                // StaleFirstConn: the response is keep-alive (the client pools
                // the socket) and the server then closes the idle connection.
                let idle_close = mode == H1Mode::StaleFirstConn && conn_index == 1;
                let body = format!("resp-{conn_index}-{served}");
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{}\r\n",
                    body.len(),
                    if close { "Connection: close\r\n" } else { "" },
                );
                if stream.write_all(head.as_bytes()).is_err()
                    || stream.write_all(body.as_bytes()).is_err()
                {
                    break;
                }
                if close || idle_close {
                    // Server-side eviction: FIN now (and RST for anything that
                    // arrives afterwards).
                    let _ = stream.shutdown(Shutdown::Both);
                    break;
                }
            }
        }
    })
}

/// Read one complete request (head + declared body) off `stream`.
/// `buf` carries over-read bytes between calls (keep-alive pipelining safety).
fn read_request(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Option<String> {
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = find(buf, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_string();
            let cl = content_length(&head).unwrap_or(0);
            let total = end + 4 + cl;
            while buf.len() < total {
                match stream.read(&mut chunk) {
                    Ok(0) => return None,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(_) => return None,
                }
            }
            let full = String::from_utf8_lossy(&buf[..total]).to_string();
            buf.drain(..total);
            return Some(full);
        }
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => return None,
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn content_length(head: &str) -> Option<usize> {
    head.lines().find_map(|l| {
        let (n, v) = l.split_once(':')?;
        n.eq_ignore_ascii_case("content-length")
            .then(|| v.trim().parse::<usize>().ok())
            .flatten()
    })
}

/// Wake the bounded accept loop so its thread can exit and be joined. The
/// listener was cloned into the server thread; connecting on the kept handle
/// still lands on the same socket. The half-close makes the server's next
/// read return EOF at once, so no test waits out the read timeout.
fn wakeup(listener: &TcpListener) {
    if let Ok(addr) = listener.local_addr() {
        if let Ok(s) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) {
            let _ = s.shutdown(Shutdown::Write);
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP/2 fixture server (rustls, ALPN h2)
// ---------------------------------------------------------------------------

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

/// Accept loop that counts TCP connections and serves each on its own thread.
fn h2_serve(
    listener: TcpListener,
    accepts: Arc<AtomicUsize>,
    requests: Arc<AtomicUsize>,
    max_accepts: usize,
    goaway_after: Option<usize>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        for _ in 0..max_accepts {
            let Ok((stream, _)) = listener.accept() else { break };
            accepts.fetch_add(1, Ordering::SeqCst);
            let requests = Arc::clone(&requests);
            thread::spawn(move || serve_h2_conn(stream, requests, goaway_after));
        }
    })
}

/// Minimal HTTP/2 server: preface SETTINGS exchange, then one 200 response
/// per HEADERS until the peer goes away.
fn serve_h2_conn(stream: TcpStream, requests: Arc<AtomicUsize>, goaway_after: Option<usize>) {
    stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
    let conn = match ServerConnection::new(Arc::new(server_config())) {
        Ok(c) => c,
        Err(_) => return,
    };
    let mut tls = StreamOwned::new(conn, stream);

    // Server preface SETTINGS first (RFC 9113 §3.4).
    let settings = Frame {
        header: FrameHeader { length: 0, frame_type: FrameType::Settings, flags: 0, stream_id: 0 },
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

    // Client connection preface (24 bytes).
    let mut preface = [0u8; 24];
    if tls.read_exact(&mut preface).is_err() {
        return;
    }

    let mut encoder = Encoder::new();
    let mut served_local = 0usize;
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
                if ack.write_to(&mut tls).is_err() {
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
            FramePayload::Headers { header_block, .. } => {
                requests.fetch_add(1, Ordering::SeqCst);
                served_local += 1;
                let sid = frame.header.stream_id;
                let mut dec = Decoder::new();
                let decoded = dec.decode(header_block).unwrap_or_default();
                let status = decoded
                    .iter()
                    .find(|(n, _)| n == ":status")
                    .map(|(_, v)| v.clone())
                    .unwrap_or_else(|| "200".to_string());
                let block = encoder.encode(&[
                    (":status".to_string(), status),
                    ("content-length".to_string(), H2_BODY.len().to_string()),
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
                        data: H2_BODY.to_vec(),
                        padded: false,
                        end_stream: true,
                    },
                };
                if h.write_to(&mut tls).is_err() || d.write_to(&mut tls).is_err() {
                    break;
                }
                let _ = tls.flush();
                if goaway_after.is_some_and(|n| served_local >= n) {
                    let goaway = Frame {
                        header: FrameHeader {
                            length: 0,
                            frame_type: FrameType::GoAway,
                            flags: 0,
                            stream_id: 0,
                        },
                        payload: FramePayload::GoAway {
                            last_stream_id: sid,
                            error_code: net::h2::frames::ErrorCode::NoError,
                            debug_data: Vec::new(),
                        },
                    };
                    let _ = goaway.write_to(&mut tls);
                    let _ = tls.flush();
                    // Graceful close: shut the write half and drain the
                    // peer's remaining frames (e.g. our SETTINGS ACK) before
                    // dropping the socket. Closing with unread input would
                    // emit a TCP RST that can discard the just-written
                    // response bytes, turning a clean GOAWAY into a client
                    // read error (and an extra retry).
                    let _ = tls.sock.shutdown(Shutdown::Write);
                    while Frame::decode(&mut tls).is_ok() {}
                    break;
                }
            }
            FramePayload::GoAway { .. } => break,
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn h1_keepalive_pool_reuses_one_tcp_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    // 1 real accept + 1 wakeup.
    let server = h1_server(listener.try_clone().expect("clone listener"), Arc::clone(&accepts), H1Mode::KeepAlive, 2);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
    for i in 0..5 {
        let resp = client.fetch_once(&Request::get(url.clone())).expect("GET succeeds");
        assert_eq!(resp.status, 200);
        // Body proves the SAME connection served every request in order.
        assert_eq!(resp.body, format!("resp-1-{}", i + 1).into_bytes());
    }
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "5 sequential requests must reuse ONE keep-alive socket (Chrome reuses)"
    );
    assert_eq!(client.idle_count(), 1, "the socket sits idle in the pool afterwards");

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_close_header_evicts_pooled_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    // 5 real accepts + 1 wakeup.
    let server = h1_server(
        listener.try_clone().expect("clone listener"),
        Arc::clone(&accepts),
        H1Mode::CloseHeader,
        6,
    );

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
    for i in 0..5 {
        let resp = client.fetch_once(&Request::get(url.clone())).expect("GET succeeds");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, format!("resp-{}-1", i + 1).into_bytes());
    }
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        5,
        "`Connection: close` must evict: one socket per request, none pooled"
    );
    assert_eq!(client.idle_count(), 0, "nothing is retained after a close");

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_stale_conn_retry_opens_and_pools_a_fresh_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    // 2 real accepts + 1 wakeup.
    let server = h1_server(
        listener.try_clone().expect("clone listener"),
        Arc::clone(&accepts),
        H1Mode::StaleFirstConn,
        3,
    );

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();

    let r1 = client.fetch_once(&Request::get(url.clone())).expect("first GET");
    assert_eq!(r1.body, b"resp-1-1");

    // The pooled socket died while idle: this request must transparently
    // retry on a fresh connection.
    let r2 = client.fetch_once(&Request::get(url.clone())).expect("stale-retry GET");
    assert_eq!(r2.body, b"resp-2-1");

    // W137A: the retry's fresh connection is pooled, so the third request
    // reuses it instead of opening a third socket.
    let r3 = client.fetch_once(&Request::get(url.clone())).expect("pooled GET");
    assert_eq!(r3.body, b"resp-2-2");

    assert_eq!(
        accepts.load(Ordering::SeqCst),
        2,
        "one socket for the stale conn + one for the retry — the retry's conn is reused"
    );
    assert_eq!(client.idle_count(), 1, "the fresh retry conn is pooled (the W137A fix)");

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h1_post_on_stale_conn_is_not_retried() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    // 1 real accept + 1 wakeup.
    let server = h1_server(
        listener.try_clone().expect("clone listener"),
        Arc::clone(&accepts),
        H1Mode::StaleFirstConn,
        2,
    );

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();

    let r1 = client.fetch_once(&Request::get(url.clone())).expect("first GET");
    assert_eq!(r1.body, b"resp-1-1");

    // A POST on the dead pooled socket: the request bytes may already have
    // been delivered, so re-issuing could submit twice. The error surfaces.
    let mut post = Request::get(url.clone());
    post.method = "POST".into();
    post.body = b"data".to_vec();
    post.headers.append("Content-Type", "text/plain");
    let err = client.fetch_once(&post).expect_err("POST on a stale conn must fail");
    assert!(
        matches!(err, NetError::Io(_) | NetError::MalformedHttp(_)),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "no fresh connection may be opened for a non-idempotent retry"
    );
    assert_eq!(client.idle_count(), 0, "the dead conn was evicted");

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn h2_pool_reuses_one_tcp_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    // 1 real accept + 1 wakeup.
    let server = h2_serve(
        listener.try_clone().expect("clone listener"),
        Arc::clone(&accepts),
        Arc::clone(&requests),
        2,
        None,
    );

    // Danger mode: the fixture server uses a self-signed certificate.
    let cfg = ClientConfig {
        tls: TlsConfig { danger_accept_invalid_certs: true, ..TlsConfig::default() },
        ..ClientConfig::default()
    };
    let mut client = Client::new(cfg).expect("client builds");
    let url = Url::parse(&format!("https://127.0.0.1:{port}/a")).unwrap();

    for _ in 0..5 {
        let resp = client.fetch_once(&Request::get(url.clone())).expect("h2 GET succeeds");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, H2_BODY);
    }
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "h2 multiplexes: 5 sequential requests must ride ONE connection"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 5, "five streams on that one connection");
    assert_eq!(client.idle_count(), 1, "the h2 conn is pooled (cap: 1 per origin)");

    drop(client);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

// ---------------------------------------------------------------------------
// Measurements (W137A): connect counts + wall time, pooled vs unpooled
// ---------------------------------------------------------------------------

/// Sequential requests used by the measurement tests.
const MEASURE_N: usize = 20;

/// KYVELIX-W137A measurement: 20 sequential GETs against the loopback fixture,
/// pooled (keep-alive) vs unpooled (`trim_idle()` between requests — the
/// "open a socket per request" behaviour the pool exists to avoid).
///
/// Prints both connect counts and wall times; asserts only the connect counts,
/// which are deterministic (timings are informational — CI machines vary).
#[test]
fn pool_measurement_loopback_h1() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    // 1 pooled conn + MEASURE_N unpooled conns + 1 wakeup.
    let server = h1_server(
        listener.try_clone().expect("clone listener"),
        Arc::clone(&accepts),
        H1Mode::KeepAlive,
        MEASURE_N + 2,
    );
    let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();

    // --- pooled (keep-alive reuse) ---
    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let t0 = std::time::Instant::now();
    for _ in 0..MEASURE_N {
        let resp = client.fetch_once(&Request::get(url.clone())).expect("GET succeeds");
        assert_eq!(resp.status, 200);
    }
    let pooled = t0.elapsed();
    let pooled_accepts = accepts.load(Ordering::SeqCst);
    assert_eq!(pooled_accepts, 1, "pooled: 20 sequential requests reuse ONE socket");
    assert_eq!(client.idle_count(), 1);
    drop(client);

    // --- unpooled (trim_idle between requests = a fresh socket each time) ---
    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let t1 = std::time::Instant::now();
    for _ in 0..MEASURE_N {
        let resp = client.fetch_once(&Request::get(url.clone())).expect("GET succeeds");
        assert_eq!(resp.status, 200);
        client.trim_idle();
    }
    let unpooled = t1.elapsed();
    let unpooled_accepts = accepts.load(Ordering::SeqCst) - pooled_accepts;
    assert_eq!(unpooled_accepts, MEASURE_N, "unpooled: one socket per request");
    drop(client);

    println!(
        "W137A loopback h1, {MEASURE_N} sequential GETs:\n  \
         pooled   : {pooled_accepts} TCP connect(s), {pooled:?} total ({:?}/req)\n  \
         unpooled : {unpooled_accepts} TCP connect(s), {unpooled:?} total ({:?}/req)",
        pooled / MEASURE_N as u32,
        unpooled / MEASURE_N as u32,
    );

    wakeup(&listener);
    server.join().expect("fixture server exits");
}

/// KYVELIX-W137A measurement: the stale-connection scenario the fix targets.
/// The fixture closes the FIRST connection after its first (keep-alive)
/// response, so request #2 finds a dead socket in the pool and must retry.
///
/// With the fix the retry's fresh connection is POOLED, so requests #3..#N
/// ride it: 2 TCP connects total. Without it the retry's socket is dropped and
/// every later request opens its own: N+1 connects.
#[test]
fn pool_measurement_stale_retry_loopback() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    // 2 real accepts (the stale conn + the pooled retry conn) + 1 wakeup.
    let server = h1_server(
        listener.try_clone().expect("clone listener"),
        Arc::clone(&accepts),
        H1Mode::StaleFirstConn,
        3,
    );
    let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let t0 = std::time::Instant::now();
    for _ in 0..MEASURE_N {
        let resp = client.fetch_once(&Request::get(url.clone())).expect("GET succeeds");
        assert_eq!(resp.status, 200);
    }
    let elapsed = t0.elapsed();
    let total = accepts.load(Ordering::SeqCst);
    assert_eq!(
        total, 2,
        "W137A: the stale conn plus ONE pooled retry conn serve all {MEASURE_N} requests"
    );
    assert_eq!(client.idle_count(), 1, "the retry conn is pooled");
    drop(client);

    println!(
        "W137A loopback h1 stale-retry, {MEASURE_N} sequential GETs (server closes conn #1):\n  \
         {total} TCP connect(s), {elapsed:?} total ({:?}/req)",
        elapsed / MEASURE_N as u32,
    );

    wakeup(&listener);
    server.join().expect("fixture server exits");
}

/// KYVELIX-W137A measurement: 20 sequential GETs to a live origin over the
/// real TLS + ALPN path (h2 where the origin offers it), pooled vs unpooled.
///
/// `#[ignore]`d because it needs the network; run with
/// `cargo test -p net --test pool_reuse pool_measurement_live -- --ignored --nocapture`.
#[test]
#[ignore = "needs network access to a live origin"]
fn pool_measurement_live_origin() {
    let live = std::env::var("W137A_LIVE_URL")
        .unwrap_or_else(|_| "https://example.com/".to_string());
    let url = Url::parse(&live).expect("live url parses");

    let run = |trim: bool| -> (std::time::Duration, usize) {
        let mut client = Client::new(ClientConfig::default()).expect("client builds");
        let t = std::time::Instant::now();
        for _ in 0..MEASURE_N {
            let resp = client.fetch_once(&Request::get(url.clone())).expect("live GET succeeds");
            assert_eq!(resp.status, 200);
            if trim {
                client.trim_idle();
            }
        }
        let elapsed = t.elapsed();
        let idle = client.idle_count();
        drop(client);
        (elapsed, idle)
    };

    let (pooled, pooled_idle) = run(false);
    let (unpooled, unpooled_idle) = run(true);
    println!(
        "W137A live {live}, {MEASURE_N} sequential GETs:\n  \
         pooled   : {pooled:?} total ({:?}/req), idle conns left: {pooled_idle}\n  \
         unpooled : {unpooled:?} total ({:?}/req), idle conns left: {unpooled_idle}",
        pooled / MEASURE_N as u32,
        unpooled / MEASURE_N as u32,
    );
}
// ---------------------------------------------------------------------------
// KYVELIX-W401A: per-identity shared pools across tabs
// ---------------------------------------------------------------------------

/// A client config for a named identity (the cdp persona pin shape) that
/// accepts the fixture's self-signed certificate.
fn w401a_cfg(identity: &str) -> ClientConfig {
    ClientConfig {
        tls: TlsConfig {
            identity: identity.to_string(),
            danger_accept_invalid_certs: true,
            ..TlsConfig::default()
        },
        h3_enabled: false,
        ..ClientConfig::default()
    }
}

#[test]
fn w401a_same_identity_tabs_share_one_h2_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    // 1 real accept + 1 wakeup.
    let server = h2_serve(
        listener.try_clone().expect("clone listener"),
        Arc::clone(&accepts),
        Arc::clone(&requests),
        2,
        None,
    );
    let url = Url::parse(&format!("https://127.0.0.1:{port}/a")).unwrap();

    // Tab A opens the identity's shared connection.
    {
        let mut a = Client::new(w401a_cfg("w401a-share-h2")).expect("client A");
        let r = a.fetch_once(&Request::get(url.clone())).expect("A GET");
        assert_eq!(r.status, 200);
    }
    // Tab B (a NEW Client, same identity) reuses it: no second handshake.
    {
        let mut b = Client::new(w401a_cfg("w401a-share-h2")).expect("client B");
        let r = b.fetch_once(&Request::get(url.clone())).expect("B GET");
        assert_eq!(r.status, 200);
        let t = b.take_request_timings();
        assert_eq!(t.len(), 1);
        assert!(t[0].pooled, "tab B paid no connect/TLS");
        assert_eq!(t[0].url, url.to_string(), "per-tab attribution");
    }
    assert_eq!(accepts.load(Ordering::SeqCst), 1, "one handshake for two tabs");
    assert_eq!(requests.load(Ordering::SeqCst), 2, "two streams on that socket");

    drop(accepts);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn w401a_two_identities_never_share() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    // 2 real accepts + 1 wakeup.
    let server = h2_serve(
        listener.try_clone().expect("clone listener"),
        Arc::clone(&accepts),
        Arc::clone(&requests),
        3,
        None,
    );
    let url = Url::parse(&format!("https://127.0.0.1:{port}/iso")).unwrap();

    let mut a = Client::new(w401a_cfg("w401a-iso-a")).expect("client A");
    assert_eq!(a.fetch_once(&Request::get(url.clone())).expect("A GET").status, 200);
    let mut b = Client::new(w401a_cfg("w401a-iso-b")).expect("client B");
    assert_eq!(b.fetch_once(&Request::get(url.clone())).expect("B GET").status, 200);
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        2,
        "different identities must never share a socket (correlation leak)"
    );

    drop(a);
    drop(b);
    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn w401a_concurrent_tabs_cold_start_one_handshake() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    // 1 real accept (cold single-flight) + 1 wakeup.
    let server = h2_serve(
        listener.try_clone().expect("clone listener"),
        Arc::clone(&accepts),
        Arc::clone(&requests),
        2,
        None,
    );
    let url = Url::parse(&format!("https://127.0.0.1:{port}/c")).unwrap();

    let barrier = Arc::new(std::sync::Barrier::new(3));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let url = url.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let mut c = Client::new(w401a_cfg("w401a-concurrent")).expect("client");
            barrier.wait();
            let r = c.fetch_once(&Request::get(url.clone())).expect("concurrent GET");
            let ring = c.take_request_timings();
            (r.status, ring)
        }));
    }
    barrier.wait();
    let mut pooled = 0;
    let mut connect_paid = 0;
    for h in handles {
        let (status, ring) = h.join().expect("tab joins");
        assert_eq!(status, 200);
        assert_eq!(ring.len(), 1);
        assert_eq!(ring[0].url, url.to_string(), "each tab attributed its own URL");
        if ring[0].pooled {
            pooled += 1;
        }
        if ring[0].t_tcp_ms > 0.0 || ring[0].t_tls_ms > 0.0 {
            connect_paid += 1;
        }
    }
    assert_eq!(accepts.load(Ordering::SeqCst), 1, "cold tabs share ONE handshake");
    assert_eq!(requests.load(Ordering::SeqCst), 2, "both requests were served");
    assert_eq!(connect_paid, 1, "exactly one tab paid TCP/TLS");
    assert_eq!(pooled, 1, "exactly one tab reports the pooled hop");

    wakeup(&listener);
    server.join().expect("fixture server exits");
}

#[test]
fn w401a_shared_h2_goaway_retries_on_fresh_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    // 2 real accepts (GOAWAY connection + retry) + 1 wakeup.
    let server = h2_serve(
        listener.try_clone().expect("clone listener"),
        Arc::clone(&accepts),
        Arc::clone(&requests),
        3,
        Some(1),
    );
    let url = Url::parse(&format!("https://127.0.0.1:{port}/g")).unwrap();

    {
        let mut a = Client::new(w401a_cfg("w401a-goaway")).expect("client A");
        assert_eq!(a.fetch_once(&Request::get(url.clone())).expect("A GET").status, 200);
    }
    // The first connection GOAWAYed after its one response; the next tab must
    // transparently open a fresh connection and succeed.
    {
        let mut b = Client::new(w401a_cfg("w401a-goaway")).expect("client B");
        let r = b.fetch_once(&Request::get(url.clone())).expect("B GET after GOAWAY");
        assert_eq!(r.status, 200);
    }
    assert_eq!(accepts.load(Ordering::SeqCst), 2, "GOAWAY re-opened exactly once");
    assert_eq!(requests.load(Ordering::SeqCst), 2, "both responses were served");

    wakeup(&listener);
    server.join().expect("fixture server exits");
}
