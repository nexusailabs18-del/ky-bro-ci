//! KYVELIX-W300A: multiplexed batch fetch, preconnect, and TLS session
//! resumption through the REAL client path.
//!
//! The latency work (wave 300) added three things to `crates/net`:
//!
//!  1. `H2Conn::roundtrip_many` + `Client::fetch_many` — a group of same-origin
//!     body-less GET/HEAD requests is written to ONE HTTP/2 connection before
//!     any response is read, so the peer processes the streams concurrently
//!     (Chrome's subresource shape) instead of paying one serialized round
//!     trip per request.
//!  2. `Client::preconnect` / `preconnect_all` — DNS + TCP + TLS + the h2
//!     preface happen before the first real request, and the hosts resolve in
//!     parallel.
//!  3. TLS session resumption (W138A/W139A) verified end-to-end through
//!     `Client` — the harness measured it live; these tests lock the
//!     behaviour in so a future refactor cannot silently stop offering.
//!
//! The fixture is a loopback rustls server that negotiates ALPN `h2` and
//! speaks a minimal HTTP/2 exchange, adapted from `tests/h2_live.rs`. It
//! records how many TCP connections it accepted and which stream ids each
//! carried, which is what proves multiplexing (one connection, N odd
//! streams) rather than merely "the requests succeeded".

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use net::h2::frames::{
    CONNECTION_PREFACE, ErrorCode, Frame, FrameHeader, FramePayload, FrameType, Setting, SettingId,
    flags,
};
use net::h2::hpack::Encoder;
use net::tls::session::{cache_key_for, session_store};
use net::{Client, ClientConfig, Request, TlsConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use url::Url;

/// Self-signed fixture certificate (shared with the other live tests here).
const CERT_PEM: &str = include_str!("../examples/ja3_prototype_cert.pem");
const KEY_PEM: &str = include_str!("../examples/ja3_prototype_key.pem");

/// Body the fixture returns for every stream it serves.
const RESPONSE_BODY: &[u8] = b"KYVELIX-W300A-OK";

/// KYVELIX-W351A: how much later than the rest of its group the deferred
/// stream's answer goes out, so a per-stream completion order is observable
/// rather than a µs coin flip.
const DEFERRED_GAP: Duration = Duration::from_millis(25);

/// How long the fixture blocks on socket I/O before giving up.
const IO_TIMEOUT: Duration = Duration::from_secs(10);

/// What the fixture observed across all of its connections.
#[derive(Default)]
struct Capture {
    /// TCP connections accepted (each one is a full TLS handshake).
    conns: usize,
    /// Stream ids per connection, in arrival order.
    per_conn_streams: Vec<Vec<u32>>,
    /// The connection preface (recorded once).
    preface: Vec<u8>,
    /// The client's SETTINGS, as the server decoded them.
    settings: Vec<(u16, u32)>,
    /// Streams the server reset (for the per-stream isolation test).
    rst_sent: Vec<u32>,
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
    // h2 first, so the client negotiates h2 (Chrome's ALPN order).
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    cfg
}

/// Serve one HTTP/2 connection: SETTINGS exchange, then `expected` requests.
///
/// A stream whose id is in `rst` is answered with RST_STREAM(REFUSED_STREAM)
/// instead of a response — the per-stream failure the batch must isolate.
/// Every other HEADERS gets a 200 with [`RESPONSE_BODY`].
///
/// `defer_first` holds the FIRST stream's response back until every other
/// stream has been answered, so the peer emits its header blocks in an order
/// the client did not send them in. HPACK's dynamic table is connection-wide
/// (RFC 7541 §2.2): the fixture's encoder inserts `content-type` /
/// `content-length` on the first block and indexes them on every later one,
/// so a client that decoded the blocks in SEND order instead of WIRE order
/// fails on the first dynamic reference. That is the regression this mode
/// exists to catch.
fn h2_conn_server(
    mut tls: StreamOwned<ServerConnection, TcpStream>,
    cap: Arc<Mutex<Capture>>,
    expected: usize,
    rst: &[u32],
    defer_first: bool,
) {
    // One encoder per CONNECTION: its dynamic table is shared by every
    // response, exactly like a real server's.
    let mut encoder = Encoder::new();

    // Server SETTINGS first. MAX_CONCURRENT_STREAMS is advertised generously
    // so the fixture never artificially caps the client's batch.
    let server_settings = Frame {
        header: FrameHeader { length: 0, frame_type: FrameType::Settings, flags: 0, stream_id: 0 },
        payload: FramePayload::Settings {
            settings: vec![
                Setting { id: SettingId::InitialWindowSize, value: 65_535 },
                Setting { id: SettingId::MaxFrameSize, value: 16_384 },
                Setting { id: SettingId::MaxConcurrentStreams, value: 250 },
            ],
            ack: false,
        },
    };
    server_settings.write_to(&mut tls).ok();
    tls.flush().ok();

    // The 24-byte connection preface.
    let mut preface = [0u8; 24];
    if tls.read_exact(&mut preface).is_err() {
        return;
    }

    let mut respond = |tls: &mut StreamOwned<ServerConnection, TcpStream>, sid: u32| {
        let resp_headers = vec![
            (":status".to_string(), "200".to_string()),
            ("content-type".to_string(), "text/plain".to_string()),
            ("content-length".to_string(), RESPONSE_BODY.len().to_string()),
        ];
        let block = encoder.encode(&resp_headers);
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
        h.write_to(tls).ok();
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
        d.write_to(tls).ok();
        tls.flush().ok();
    };

    let mut seen = 0usize;
    let mut stream_ids = Vec::new();
    let mut first_sid: Option<u32> = None;
    let mut deferred: Vec<u32> = Vec::new();
    loop {
        let frame = match Frame::decode(&mut tls) {
            Ok(f) => f,
            Err(_) => break,
        };
        match &frame.payload {
            FramePayload::Settings { ack: false, settings } => {
                cap.lock().unwrap().settings =
                    settings.iter().map(|s| (s.id.to_u16(), s.value)).collect();
                let ack = Frame {
                    header: FrameHeader {
                        length: 0,
                        frame_type: FrameType::Settings,
                        flags: flags::SETTINGS_ACK,
                        stream_id: 0,
                    },
                    payload: FramePayload::Settings { settings: Vec::new(), ack: true },
                };
                ack.write_to(&mut tls).ok();
                tls.flush().ok();
            }
            FramePayload::Headers { .. } => {
                let sid = frame.header.stream_id;
                stream_ids.push(sid);
                seen += 1;
                if first_sid.is_none() {
                    first_sid = Some(sid);
                }
                if rst.contains(&sid) {
                    cap.lock().unwrap().rst_sent.push(sid);
                    let rst_frame = Frame {
                        header: FrameHeader {
                            length: 4,
                            frame_type: FrameType::RstStream,
                            flags: 0,
                            stream_id: sid,
                        },
                        payload: FramePayload::RstStream { error_code: ErrorCode::RefusedStream },
                    };
                    rst_frame.write_to(&mut tls).ok();
                    tls.flush().ok();
                } else if defer_first && first_sid == Some(sid) {
                    // Answer this one LAST: the wire order of the header
                    // blocks then differs from the client's send order.
                    deferred.push(sid);
                } else {
                    respond(&mut tls, sid);
                }
                if seen >= expected {
                    break;
                }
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
                ack.write_to(&mut tls).ok();
                tls.flush().ok();
            }
            FramePayload::GoAway { .. } => break,
            _ => {}
        }
    }

    // The deferred stream's response goes out after every other one.
    //
    // KYVELIX-W351A: a deliberate gap, so the deferred stream's completion is
    // unambiguously the last one even under load. Loopback round trips are µs,
    // and a test that asserts an ORDER must not depend on a coin flip.
    thread::sleep(DEFERRED_GAP);
    for sid in deferred {
        respond(&mut tls, sid);
    }

    {
        let mut c = cap.lock().unwrap();
        c.per_conn_streams.push(stream_ids);
        if c.preface.is_empty() {
            c.preface = preface.to_vec();
        }
    }
    drain_inflight(&mut tls);
}

/// Consume whatever the client still has in flight before the socket is
/// dropped, so closing never answers with RST under a completed request.
fn drain_inflight(tls: &mut StreamOwned<ServerConnection, TcpStream>) {
    let timeout = Some(Duration::from_millis(250));
    tls.get_ref().set_read_timeout(timeout).ok();
    while let Ok(frame) = Frame::decode(tls) {
        let name = match &frame.payload {
            FramePayload::Settings { ack: true, .. } => "SETTINGS_ACK",
            FramePayload::Ping { ack: true, .. } => "PING_ACK",
            FramePayload::Ping { ack: false, .. } => "PING",
            FramePayload::WindowUpdate { .. } if frame.header.stream_id == 0 => "WINDOW_UPDATE",
            FramePayload::Headers { .. } => "HEADERS",
            _ => continue,
        };
        let _ = name;
    }
    tls.get_ref().set_read_timeout(None).ok();
}

/// Accept exactly `max_conns` connections, serving `per_conn` requests each
/// (resetting the streams named in `rst`).
///
/// One shared `Arc<ServerConfig>` spans every connection: rustls keeps issued
/// tickets in `ServerConfig::session_storage`, so a per-connection config
/// would give each connection its own cache and never accept a resumption.
fn serve(
    listener: TcpListener,
    cap: Arc<Mutex<Capture>>,
    per_conn: usize,
    max_conns: usize,
    rst: Vec<u32>,
    defer_first: bool,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let cfg = Arc::new(server_config());
        for _ in 0..max_conns {
            let Ok((stream, _)) = listener.accept() else { break };
            stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
            stream.set_nodelay(true).ok();
            cap.lock().unwrap().conns += 1;
            let conn = match ServerConnection::new(Arc::clone(&cfg)) {
                Ok(c) => c,
                Err(_) => break,
            };
            h2_conn_server(
                StreamOwned::new(conn, stream),
                Arc::clone(&cap),
                per_conn,
                &rst,
                defer_first,
            );
        }
    })
}

/// A client in danger mode (the fixture certificate is self-signed) under a
/// per-test TLS identity, so the process-global session store stays
/// partitioned between tests.
fn test_client(identity: &str) -> Client {
    let cfg = ClientConfig {
        tls: TlsConfig {
            danger_accept_invalid_certs: true,
            identity: identity.to_string(),
            ..TlsConfig::default()
        },
        ..ClientConfig::default()
    };
    Client::new(cfg).expect("client builds")
}

/// Bind a fixture and return its base URL plus the capture handle.
///
/// `defer_first` holds the first stream's response back until every other
/// stream has been answered (see [`h2_conn_server`]).
fn fixture(
    per_conn: usize,
    max_conns: usize,
    rst: Vec<u32>,
    defer_first: bool,
) -> (Url, Arc<Mutex<Capture>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let addr = listener.local_addr().expect("server address");
    let cap = Arc::new(Mutex::new(Capture::default()));
    let server = serve(listener, Arc::clone(&cap), per_conn, max_conns, rst, defer_first);
    let base = Url::parse(&format!("https://127.0.0.1:{}", addr.port())).expect("base url");
    (base, cap, server)
}

fn subresource_reqs(base: &Url, n: usize) -> Vec<Request> {
    (0..n)
        .map(|i| Request::get(base.join(&format!("sub{i}.js")).expect("join path")))
        .collect()
}

// ---------------------------------------------------------------------------
// A. fetch_many: multiplexed batch
// ---------------------------------------------------------------------------

#[test]
fn fetch_many_multiplexes_one_connection() {
    let (base, cap, server) = fixture(6, 1, Vec::new(), false);
    let mut client = test_client("w300a-mpx");

    let reqs = subresource_reqs(&base, 6);
    let results = client.fetch_many(&reqs);

    assert_eq!(results.len(), 6, "one result per request, in request order");
    for (i, r) in results.iter().enumerate() {
        let resp = r
            .as_ref()
            .unwrap_or_else(|e| panic!("request {i} must succeed over the batch: {e}"));
        assert_eq!(resp.status, 200, "request {i}");
        assert_eq!(resp.body, RESPONSE_BODY, "request {i}");
        assert_eq!(resp.header("content-type"), Some("text/plain"), "request {i}");
    }

    let _ = server.join();
    let c = cap.lock().unwrap();
    assert_eq!(c.conns, 1, "the whole batch must share ONE TCP/TLS connection");
    assert_eq!(
        c.per_conn_streams,
        vec![vec![1, 3, 5, 7, 9, 11]],
        "six odd client stream ids on the single connection (1, 3, 5, ...)"
    );
    assert_eq!(c.preface, CONNECTION_PREFACE.to_vec(), "preface sent once per connection");
    assert_eq!(c.settings.len(), 5, "the client's Chrome SETTINGS (4 known + GREASE)");
    assert!(c.rst_sent.is_empty(), "no stream was reset in this test");
}

#[test]
fn fetch_many_isolates_one_reset_stream() {
    // The server resets stream 3 — the SECOND request's stream. The batch
    // must fail exactly that slot and still complete the other five.
    let (base, cap, server) = fixture(6, 1, vec![3], false);
    let mut client = test_client("w300a-rst");

    let reqs = subresource_reqs(&base, 6);
    let results = client.fetch_many(&reqs);

    assert_eq!(results.len(), 6);
    for (i, r) in results.iter().enumerate() {
        if i == 1 {
            let e = r
                .as_ref()
                .err()
                .unwrap_or_else(|| panic!("the reset stream must fail"));
            let msg = e.to_string();
            assert!(
                msg.contains("reset") || msg.contains("RST") || msg.contains("stream 3"),
                "the failure must name the reset stream: {msg}"
            );
        } else {
            let resp = r
                .as_ref()
                .unwrap_or_else(|e| panic!("request {i} must survive its neighbour's reset: {e}"));
            assert_eq!(resp.status, 200, "request {i}");
            assert_eq!(resp.body, RESPONSE_BODY, "request {i}");
        }
    }

    let _ = server.join();
    let c = cap.lock().unwrap();
    assert_eq!(c.rst_sent, vec![3], "the fixture reset exactly stream 3");
    assert_eq!(c.conns, 1, "one reset stream must not cost a new connection");
}

#[test]
fn fetch_many_matches_sequential_fetches() {
    // Byte-identical behaviour proof: the same six requests driven through
    // `fetch_many` and through six `fetch_once` calls (on independent
    // fixtures and clients) must produce the same responses.
    let (base_a, cap_a, server_a) = fixture(6, 1, Vec::new(), false);
    let (base_b, cap_b, server_b) = fixture(6, 1, Vec::new(), false);
    let mut client_a = test_client("w300a-eq-a");
    let mut client_b = test_client("w300a-eq-b");

    let reqs_a = subresource_reqs(&base_a, 6);
    let reqs_b = subresource_reqs(&base_b, 6);
    let batched = client_a.fetch_many(&reqs_a);
    let sequential: Vec<Result<net::Response, net::NetError>> =
        reqs_b.iter().map(|r| client_b.fetch_once(r)).collect();

    assert_eq!(batched.len(), sequential.len());
    for (i, (b, s)) in batched.iter().zip(sequential.iter()).enumerate() {
        let b = b.as_ref().unwrap_or_else(|e| panic!("batched {i}: {e}"));
        let s = s.as_ref().unwrap_or_else(|e| panic!("sequential {i}: {e}"));
        assert_eq!(b.status, s.status, "request {i} status");
        assert_eq!(b.body, s.body, "request {i} body");
        assert_eq!(b.header("content-type"), s.header("content-type"), "request {i}");
        assert_eq!(b.http_minor, s.http_minor, "request {i} protocol version");
    }

    let _ = server_a.join();
    let _ = server_b.join();
    let a = cap_a.lock().unwrap();
    let b = cap_b.lock().unwrap();
    assert_eq!(a.conns, 1, "the batch used one connection");
    assert_eq!(
        b.conns, 1,
        "six sequential fetches reuse the pooled h2 connection (W137A: one idle h2 socket per origin)"
    );
    assert_eq!(b.per_conn_streams, vec![vec![1, 3, 5, 7, 9, 11]], "same stream ladder, serialized");
}

#[test]
fn fetch_many_handles_empty_and_single() {
    let mut client = test_client("w300a-edge");
    assert!(client.fetch_many(&[]).is_empty(), "an empty batch is an empty result");

    let (base, cap, server) = fixture(1, 1, Vec::new(), false);
    let reqs = subresource_reqs(&base, 1);
    let results = client.fetch_many(&reqs);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].as_ref().expect("single batch request").status, 200);

    let _ = server.join();
    let c = cap.lock().unwrap();
    assert_eq!(c.per_conn_streams, vec![vec![1]], "a single batch request is stream 1");
}

#[test]
fn fetch_many_decodes_heads_in_wire_order_not_send_order() {
    // The fixture answers every stream EXCEPT the first, then the first one
    // last. Its encoder inserts `content-type` / `content-length` into its
    // dynamic table on the first block it emits and indexes them on every
    // later block, so the wire order of the header blocks is the reverse of
    // the client's send order.
    //
    // HPACK's dynamic table is connection-wide state (RFC 7541 §2.2): a
    // block may only be decoded after every block the peer emitted BEFORE it.
    // A batch reader that decoded each stream's head when it got around to
    // that stream would apply the table updates in send order and fail on the
    // first dynamic reference with "invalid static/dynamic index N" — which
    // is exactly what this test caught during wave 300.
    let (base, cap, server) = fixture(6, 1, Vec::new(), true);
    let mut client = test_client("w300a-hpack-order");

    let reqs = subresource_reqs(&base, 6);
    let results = client.fetch_many(&reqs);

    assert_eq!(results.len(), 6);
    for (i, r) in results.iter().enumerate() {
        let resp = r
            .as_ref()
            .unwrap_or_else(|e| panic!("request {i} must decode despite out-of-order heads: {e}"));
        assert_eq!(resp.status, 200, "request {i}");
        assert_eq!(resp.body, RESPONSE_BODY, "request {i}");
        assert_eq!(resp.header("content-type"), Some("text/plain"), "request {i}");
    }

    let _ = server.join();
    let c = cap.lock().unwrap();
    assert_eq!(c.conns, 1, "still one connection");
    assert_eq!(c.per_conn_streams, vec![vec![1, 3, 5, 7, 9, 11]], "the client sent in id order");
}

// ---------------------------------------------------------------------------
// A2. KYVELIX-W351A: a concurrent group's per-stream timing
// ---------------------------------------------------------------------------

#[test]
fn each_stream_records_its_own_first_byte_and_completion() {
    // A multiplexed group is concurrent: the peer answers its streams at
    // different instants, so each one's record must carry ITS OWN first byte
    // and completion — not the instant the group returned.
    //
    // The fixture answers every stream except the FIRST, then the first one
    // last, so the streams complete in the reverse of send order. Before
    // W351A every request of a batch shared one first byte and one
    // completion stamp (the group's return), which made the per-stream phase
    // split of a concurrent fetch a fiction: six identical records.
    let (base, cap, server) = fixture(6, 1, Vec::new(), true);
    let mut client = test_client("w351a-stream-timing");

    let reqs = subresource_reqs(&base, 6);
    let results = client.fetch_many(&reqs);
    let ring = client.take_request_timings();

    assert_eq!(results.len(), 6);
    for (i, r) in results.iter().enumerate() {
        assert_eq!(r.as_ref().expect("ok").status, 200, "request {i}");
    }
    assert_eq!(ring.len(), 6, "one record per stream of the group");

    // The fixture holds the FIRST stream's answer back by DEFERRED_GAP, so
    // that stream's FIRST BYTE lands measurably after every other stream's.
    // Before W351A every request of a batch carried the GROUP's first byte
    // (one shared stamp), which this assertion cannot survive.
    let deferred = &ring[0];
    for (i, other) in ring.iter().enumerate().skip(1) {
        assert!(
            deferred.t_first_byte_ms > other.t_first_byte_ms + DEFERRED_GAP.as_millis() as f64 / 2.0,
            "the deferred stream 0 must report the LAST first byte: it sees it \
             at {:.2}ms, but stream {i} saw its own at {:.2}ms",
            deferred.t_first_byte_ms,
            other.t_first_byte_ms
        );
    }

    // Completions are NOT one shared stamp either: the group's members finish
    // at different instants, and a record that says otherwise is a fiction.
    let totals: Vec<f64> = ring.iter().map(|r| r.t_total_ms).collect();
    let distinct: std::collections::HashSet<u64> =
        totals.iter().map(|t| (t * 1e3) as u64).collect();
    assert!(
        distinct.len() >= 2,
        "the group's streams must report distinct completions, got {totals:?}"
    );

    // Each stream's first byte is inside its own hop, and its completion after.
    for (i, r) in ring.iter().enumerate() {
        assert!(
            r.t_first_byte_ms <= r.t_total_ms + 1e-6,
            "stream {i}: first byte {:.2}ms after total {:.2}ms",
            r.t_first_byte_ms,
            r.t_total_ms
        );
        assert!(r.t_queued_ms < 5.0, "stream {i}: queue phase is the group's entry work");
        assert!(!r.stale_retry, "stream {i}: no stale connection was used");
    }
    let _ = server.join();
    let c = cap.lock().unwrap();
    assert_eq!(c.conns, 1, "still one connection for the whole group");
}

// ---------------------------------------------------------------------------
// B. preconnect
// ---------------------------------------------------------------------------

#[test]
fn preconnect_warms_the_pool_for_the_first_request() {
    let (base, cap, server) = fixture(1, 1, Vec::new(), false);
    let mut client = test_client("w300a-pre");

    client.preconnect(&base).expect("preconnect must succeed");
    assert_eq!(client.idle_count(), 1, "the warmed connection sits idle in the pool");

    let (resp, _chain) = client.fetch(Request::get(base.clone())).expect("fetch on the warm conn");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, RESPONSE_BODY);

    let _ = server.join();
    let c = cap.lock().unwrap();
    assert_eq!(
        c.conns, 1,
        "the first request reused the warmed connection instead of opening a second"
    );
    assert_eq!(
        c.per_conn_streams,
        vec![vec![1]],
        "the request is stream 1 on the preconnected connection (preface already sent)"
    );
    assert_eq!(c.preface, CONNECTION_PREFACE.to_vec(), "preface went out during preconnect");
}

#[test]
fn preconnect_is_idempotent_while_a_fresh_connection_is_pooled() {
    let (base, cap, server) = fixture(1, 1, Vec::new(), false);
    let mut client = test_client("w300a-pre2");

    client.preconnect(&base).expect("first preconnect");
    client.preconnect(&base).expect("second preconnect must be a no-op");
    assert_eq!(client.idle_count(), 1, "no second connection was opened");

    let (resp, _) = client.fetch(Request::get(base.clone())).expect("fetch");
    assert_eq!(resp.status, 200);

    let _ = server.join();
    assert_eq!(cap.lock().unwrap().conns, 1, "still exactly one connection");
}

// ---------------------------------------------------------------------------
// C. TLS session resumption through the client path
// ---------------------------------------------------------------------------

#[test]
fn tls_session_is_offered_through_the_client_path() {
    session_store().clear();
    let (base, _cap, server) = fixture(1, 3, Vec::new(), false);
    let port = base.port().expect("port");

    // Connection 1: cold cache → full handshake, harvests the ticket.
    let mut warm = test_client("w300a-tls");
    let key = cache_key_for("127.0.0.1", Some(port), "w300a-tls", TlsConfig::default().persona_profile.name());
    let resp = warm.fetch_once(&Request::get(base.clone())).expect("first fetch");
    assert_eq!(resp.status, 200);
    assert_eq!(session_store().offers(&key), 0, "a cold identity offers nothing");

    // Drop the pooled socket so the next fetch opens a NEW connection.
    warm.trim_idle();
    assert_eq!(warm.idle_count(), 0, "the pool is empty after trim_idle");

    // Connection 2: same identity → must OFFER the harvested session.
    let resp = warm.fetch_once(&Request::get(base.clone())).expect("second fetch");
    assert_eq!(resp.status, 200);
    assert_eq!(
        session_store().offers(&key),
        1,
        "the second connection must offer the session the first one harvested"
    );

    // Connection 3 under a DIFFERENT identity: it must not offer the warm
    // identity's session (identity partitioning holds through Client), and it
    // harvests its own.
    let cold_key = cache_key_for("127.0.0.1", Some(port), "w300a-tls-cold", TlsConfig::default().persona_profile.name());
    let mut cold = test_client("w300a-tls-cold");
    let resp = cold.fetch_once(&Request::get(base.clone())).expect("cold-identity fetch");
    assert_eq!(resp.status, 200);
    assert_eq!(session_store().offers(&cold_key), 0, "the cold identity offered nothing");
    assert_eq!(session_store().offers(&key), 1, "the warm identity's offer count is unchanged");
    assert!(
        session_store().session_id(&cold_key).is_some(),
        "the cold identity harvested its own session through the client path"
    );

    let _ = server.join();
}