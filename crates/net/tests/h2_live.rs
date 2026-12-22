//! Live HTTP/2 wiring + Chrome 131 fingerprint verification (M5).
//!
//! Two layers:
//!  1. `client_preface_settings_match_chrome131` — pure byte-level assertion that
//!     the emitted connection preface + SETTINGS + connection WINDOW_UPDATE match
//!     the captured Chrome 131 wire behaviour (order, values, unknown-id presence).
//!  2. `h2_live_roundtrip_through_client` — drives the REAL `net::Client` fetch
//!     path against a local rustls TLS server that negotiates ALPN `h2` and speaks
//!     a minimal HTTP/2 exchange, proving the negotiated path is h2, a full GET
//!     round-trips, and the client's HEADERS carry embedded priority + the
//!     RFC 9218 `priority` header in Chrome pseudo-header order.
//!
//! Reference capture: `tests/chrome-reference/chrome/h2-netlog.json`.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use net::h2::frames::{
    CONNECTION_PREFACE, Frame, FrameHeader, FramePayload, FrameType, Setting, SettingId, flags,
};
use net::h2::hpack::{Decoder, Encoder};
use net::{Client, ClientConfig, H2Profile, Request, TlsConfig, build_client_preface};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use url::Url;

/// Self-signed certificate for the test server (reused from the JA4 live test).
const CERT_PEM: &str = include_str!("../examples/ja3_prototype_cert.pem");
const KEY_PEM: &str = include_str!("../examples/ja3_prototype_key.pem");

/// Body the fixture h2 server returns.
const RESPONSE_BODY: &[u8] = b"KYVELIX-H2-LIVE-OK";

fn read_u32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

// ---- Layer 1: byte-level preface / SETTINGS / WINDOW_UPDATE -----------------

#[test]
fn client_preface_settings_match_chrome131() {
    let profile = H2Profile::chrome_131_windows();
    let mut buf = Vec::new();
    buf.extend_from_slice(CONNECTION_PREFACE);
    for f in build_client_preface(&profile) {
        f.encode(&mut buf);
    }

    // Connection preface magic (24 bytes).
    assert_eq!(&buf[..24], b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");

    // SETTINGS frame: [0..3]=len, [3]=type, [4]=flags, [5..9]=stream, [9..]=payload.
    let s_len = read_u32(&[0, buf[24], buf[25], buf[26]]) as usize;
    assert_eq!(buf[27], 0x04, "first frame must be SETTINGS");
    assert_eq!(read_u32(&buf[29..33]), 0, "SETTINGS on stream 0");
    let payload = &buf[33..33 + s_len];
    let ids: Vec<(u16, u32)> = payload
        .chunks_exact(6)
        .map(|c| (u16::from_be_bytes([c[0], c[1]]), u32::from_be_bytes([c[2], c[3], c[4], c[5]])))
        .collect();
    // Chrome 131 wire order 1,2,4,6 + a per-connection randomized GREASE id
    // drawn from the 0x?A?A family (value not asserted).
    assert_eq!(ids.len(), 5, "4 known + 1 randomized unknown setting");
    assert_eq!(ids[0], (0x1, 65_536), "HEADER_TABLE_SIZE");
    assert_eq!(ids[1], (0x2, 0), "ENABLE_PUSH");
    assert_eq!(ids[2], (0x4, 6_291_456), "INITIAL_WINDOW_SIZE");
    assert_eq!(ids[3], (0x6, 262_144), "MAX_HEADER_LIST_SIZE");
    assert_eq!(ids[4].0 & 0x0F0F, 0x0A0A, "GREASE id {:#06x} must be in the 0x?A?A family", ids[4].0);
    assert!(!ids.iter().any(|(id, _)| *id == 0x3), "no MAX_CONCURRENT_STREAMS");
    assert!(!ids.iter().any(|(id, _)| *id == 0x5), "no MAX_FRAME_SIZE");

    // Connection WINDOW_UPDATE frame.
    let wu = 33 + s_len;
    assert_eq!(buf[wu + 3], 0x08, "second frame must be WINDOW_UPDATE");
    assert_eq!(read_u32(&buf[wu + 5..wu + 9]), 0, "WINDOW_UPDATE on stream 0");
    assert_eq!(read_u32(&buf[wu + 9..wu + 13]), 15_663_105, "connection WINDOW_UPDATE delta");
}

// ---- Layer 2: live round-trip through the real client -----------------------

/// What the fixture server observed on the wire from the KYVELIX h2 client.
struct Capture {
    preface: Vec<u8>,
    settings: Vec<(u16, u32)>,
    conn_window_delta: Option<u32>,
    /// Client stream ids in the order HEADERS arrived (Chrome: 1, 3, 5, ...).
    stream_ids: Vec<u32>,
    /// Embedded HEADERS priority per stream: (stream_id, dep, weight, exclusive).
    /// Chrome: stream 1 (navigation) → weight 255, stream 3 (subresource) → 219.
    stream_priorities: Vec<(u32, u32, u8, bool)>,
    request_headers: Vec<(String, String)>,
    /// Every frame the client sent, in arrival order. Chrome 131's order is
    /// SETTINGS, WINDOW_UPDATE, SETTINGS-ACK, HEADERS — the ACK of the server's
    /// SETTINGS precedes the first request frame.
    frame_order: Vec<String>,
}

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
    // Offer h2 first so the client negotiates h2 (Chrome's order).
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    cfg
}

/// Minimal HTTP/2 server: preface + SETTINGS exchange, then `expected` GETs.
///
/// `coalesce` makes the server write its SETTINGS together with a PING and a
/// connection WINDOW_UPDATE in a single flush — a server may legally pack its
/// preface SETTINGS with other frames, and the client must still ACK the
/// SETTINGS before it writes its first HEADERS.
fn h2_server(
    mut tls: StreamOwned<ServerConnection, TcpStream>,
    cap: Arc<Mutex<Capture>>,
    expected: usize,
    coalesce: bool,
) {
    // Server SETTINGS first (RFC default initial window; no delta for the client).
    let server_settings = Frame {
        header: FrameHeader { length: 0, frame_type: FrameType::Settings, flags: 0, stream_id: 0 },
        payload: FramePayload::Settings {
            settings: vec![
                Setting { id: SettingId::InitialWindowSize, value: 65535 },
                Setting { id: SettingId::MaxFrameSize, value: 16384 },
            ],
            ack: false,
        },
    };
    server_settings.write_to(&mut tls).ok();
    if coalesce {
        // Same TCP segment as the SETTINGS above (no flush in between).
        let ping = Frame {
            header: FrameHeader { length: 0, frame_type: FrameType::Ping, flags: 0, stream_id: 0 },
            payload: FramePayload::Ping { opaque_data: [9, 9, 9, 9, 9, 9, 9, 9], ack: false },
        };
        ping.write_to(&mut tls).ok();
        let wu = Frame {
            header: FrameHeader {
                length: 4,
                frame_type: FrameType::WindowUpdate,
                flags: 0,
                stream_id: 0,
            },
            payload: FramePayload::WindowUpdate { window_size_increment: 1_048_576 },
        };
        wu.write_to(&mut tls).ok();
    }
    tls.flush().ok();

    // Read the 24-byte connection preface.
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
            FramePayload::Settings { ack: false, settings } => {
                cap.lock().unwrap().settings =
                    settings.iter().map(|s| (s.id.to_u16(), s.value)).collect();
                cap.lock().unwrap().frame_order.push("SETTINGS".into());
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
            FramePayload::Settings { ack: true, .. } => {
                cap.lock().unwrap().frame_order.push("SETTINGS_ACK".into());
            }
            FramePayload::WindowUpdate { window_size_increment } if frame.header.stream_id == 0 => {
                cap.lock().unwrap().conn_window_delta = Some(*window_size_increment);
                cap.lock().unwrap().frame_order.push("WINDOW_UPDATE".into());
            }
            FramePayload::Ping { ack: true, .. } => {
                cap.lock().unwrap().frame_order.push("PING_ACK".into());
            }
            FramePayload::Headers { header_block, priority, .. } => {
                let sid = frame.header.stream_id;
                let mut dec = Decoder::new();
                let decoded = dec.decode(header_block).unwrap_or_default();
                let prio = priority.map(|p| (p.stream_dependency, p.weight, p.exclusive));
                {
                    let mut c = cap.lock().unwrap();
                    c.stream_ids.push(sid);
                    c.frame_order.push(format!("HEADERS(stream={sid})"));
                    if let Some((dep, weight, exclusive)) = prio {
                        c.stream_priorities.push((sid, dep, weight, exclusive));
                    }
                    c.request_headers = decoded;
                }
                // Respond: HEADERS (:status 200 + content-type + content-length), then DATA.
                let resp_headers = vec![
                    (":status".to_string(), "200".to_string()),
                    ("content-type".to_string(), "text/plain".to_string()),
                    ("content-length".to_string(), RESPONSE_BODY.len().to_string()),
                ];
                let block = encoder.encode(&resp_headers);
                let h = Frame {
                    header: FrameHeader { length: 0, frame_type: FrameType::Headers, flags: 0, stream_id: sid },
                    payload: FramePayload::Headers {
                        header_block: block,
                        end_stream: false,
                        end_headers: true,
                        padded: false,
                        priority: None,
                    },
                };
                h.write_to(&mut tls).ok();
                let d = Frame {
                    header: FrameHeader { length: 0, frame_type: FrameType::Data, flags: 0, stream_id: sid },
                    payload: FramePayload::Data {
                        data: RESPONSE_BODY.to_vec(),
                        padded: false,
                        end_stream: true,
                    },
                };
                d.write_to(&mut tls).ok();
                tls.flush().ok();
                if cap.lock().unwrap().stream_ids.len() >= expected {
                    drain_inflight(&mut tls, &cap);
                    break;
                }
            }
            FramePayload::Ping { ack: false, opaque_data } => {
                cap.lock().unwrap().frame_order.push("PING".into());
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
}

/// After the last expected request, consume whatever the client still has in
/// Drain whatever the client still has in flight after the last response
/// (its SETTINGS ACK for our SETTINGS, any follow-up frames) before the
/// socket is dropped, recording each frame so tests can assert on trailing
/// behaviour (e.g. the client's PING-ACK).
///
/// Closing a TCP socket that still has unread bytes queued makes the kernel
/// answer with RST rather than FIN. That RST races the client's own read loop
/// and surfaces as a spurious `Io(ConnectionReset)` on a request that in fact
/// completed — this test flaked roughly 2 runs in 3 before the drain. The read
/// timeout bounds the drain so the server thread can never hang the test.
fn drain_inflight(tls: &mut StreamOwned<ServerConnection, TcpStream>, cap: &Arc<Mutex<Capture>>) {
    let timeout = Some(std::time::Duration::from_millis(250));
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
        cap.lock().unwrap().frame_order.push(name.into());
    }
    tls.get_ref().set_read_timeout(None).ok();
}

fn serve(
    listener: TcpListener,
    cap: Arc<Mutex<Capture>>,
    expected: usize,
    coalesce: bool,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let Ok((stream, _)) = listener.accept() else { return };
        let conn = match ServerConnection::new(Arc::new(server_config())) {
            Ok(c) => c,
            Err(_) => return,
        };
        h2_server(StreamOwned::new(conn, stream), cap, expected, coalesce);
    })
}

#[test]
fn h2_live_roundtrip_through_client() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let addr = listener.local_addr().expect("server address");
    let cap = Arc::new(Mutex::new(Capture {
        preface: Vec::new(),
        settings: Vec::new(),
        conn_window_delta: None,
        stream_ids: Vec::new(),
        stream_priorities: Vec::new(),
        request_headers: Vec::new(),
        frame_order: Vec::new(),
    }));
    let server = serve(listener, Arc::clone(&cap), 1, false);

    // Danger mode: the fixture server uses a self-signed certificate.
    let cfg = ClientConfig {
        tls: TlsConfig { danger_accept_invalid_certs: true, ..TlsConfig::default() },
        ..ClientConfig::default()
    };
    let mut client = Client::new(cfg).expect("client builds");
    let url = Url::parse(&format!("https://127.0.0.1:{}/chrome-ref/h2-probe.html", addr.port()))
        .unwrap();
    let mut req = Request::get(url);
    req.headers.append("user-agent", "HeadlessChrome/131.0.0.0");
    req.headers.append("accept", "text/html");

    let (resp, _chain) = client.fetch(req).expect("h2 fetch must succeed");

    // Full GET round-trips over the negotiated h2 path.
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, RESPONSE_BODY);
    assert_eq!(resp.header("content-type"), Some("text/plain"));

    let _ = server.join();

    // The negotiated path was h2 (the client drove the h2 module): the server
    // observed a valid preface + Chrome SETTINGS + HEADERS with embedded priority.
    let c = cap.lock().unwrap();
    assert_eq!(c.preface, CONNECTION_PREFACE.to_vec(), "client sent the h2 connection preface");
    assert_eq!(c.settings.len(), 5, "server saw 4 known + 1 unknown setting");
    assert_eq!(c.settings[0], (0x1, 65_536));
    assert_eq!(c.settings[1], (0x2, 0));
    assert_eq!(c.settings[2], (0x4, 6_291_456));
    assert_eq!(c.settings[3], (0x6, 262_144));
    assert_eq!(
        c.settings[4].0 & 0x0F0F,
        0x0A0A,
        "GREASE id {:#06x} present on the wire, in the 0x?A?A family",
        c.settings[4].0
    );
    assert_eq!(c.conn_window_delta, Some(15_663_105), "connection WINDOW_UPDATE delta");

    // Odd client stream id (1, 3, 5, ...).
    assert_eq!(c.stream_ids, vec![1]);

    // Embedded priority in HEADERS (has_priority): exclusive, parent 0.
    // The navigation stream is the first on the connection → HIGHEST priority
    // → logical weight 256 → wire byte 255.
    let (sid, dep, weight, exclusive) =
        *c.stream_priorities.first().expect("HEADERS carry embedded priority");
    assert_eq!(sid, 1, "first request opens stream 1");
    assert_eq!(dep, 0, "parent_stream_id");
    assert_eq!(weight, 255, "wire byte for logical weight 256 (HIGHEST)");
    assert!(exclusive, "exclusive dependency");

    // Chrome pseudo-header order + RFC 9218 priority header.
    let names: Vec<&str> = c.request_headers.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(&names[..4], &[":method", ":authority", ":scheme", ":path"]);
    assert_eq!(c.request_headers[0].1, "GET");
    assert_eq!(c.request_headers[2].1, "https");
    assert!(
        c.request_headers.iter().any(|(n, v)| n == "priority" && v == "u=0, i"),
        "RFC 9218 priority request header present"
    );
}

#[test]
fn h2_live_sequential_streams_odd_ids() {
    // Two fetches on one Client reuse the pooled h2 connection; the second
    // request must open the next odd stream id (Chrome: 1, 3, 5, ...).
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let addr = listener.local_addr().expect("server address");
    let cap = Arc::new(Mutex::new(Capture {
        preface: Vec::new(),
        settings: Vec::new(),
        conn_window_delta: None,
        stream_ids: Vec::new(),
        stream_priorities: Vec::new(),
        request_headers: Vec::new(),
        frame_order: Vec::new(),
    }));
    let server = serve(listener, Arc::clone(&cap), 2, false);

    let cfg = ClientConfig {
        tls: TlsConfig { danger_accept_invalid_certs: true, ..TlsConfig::default() },
        ..ClientConfig::default()
    };
    let mut client = Client::new(cfg).expect("client builds");
    let url = Url::parse(&format!("https://127.0.0.1:{}/a", addr.port())).unwrap();

    let (r1, _) = client.fetch(Request::get(url.clone())).expect("first h2 fetch");
    let (r2, _) = client.fetch(Request::get(url)).expect("second h2 fetch (pooled)");
    assert_eq!(r1.status, 200);
    assert_eq!(r2.status, 200);
    assert_eq!(r1.body, RESPONSE_BODY);
    assert_eq!(r2.body, RESPONSE_BODY);

    let _ = server.join();

    let c = cap.lock().unwrap();
    // Odd, monotonically +2 stream ids on the reused connection.
    assert_eq!(c.stream_ids, vec![1, 3], "client stream ids must be odd and increment by 2");
    // The preface/SETTINGS are sent once per connection, not per request.
    assert_eq!(c.settings.len(), 5);
    assert_eq!(c.settings[4].0 & 0x0F0F, 0x0A0A, "GREASE id in the 0x?A?A family");

    // Chrome's per-stream weight ladder, observed live in the w110a capture:
    // stream 1 (navigation) → HIGHEST → wire byte 255; stream 3 (subresource)
    // → MEDIUM → wire byte 219. Both exclusive with parent 0.
    assert_eq!(
        c.stream_priorities,
        vec![(1, 0, 255, true), (3, 0, 219, true)],
        "navigation stream 1 = weight 255, subresource stream 3 = weight 219"
    );
}

// ---- Frame order: SETTINGS-ACK before the first HEADERS ---------------------

/// KYVELIX-W387A: Chrome writes preface + SETTINGS + WINDOW_UPDATE + HEADERS
/// in one flight and ACKs the server's SETTINGS when its read pump sees it —
/// it does NOT wait a round trip for the server's SETTINGS before HEADERS.
/// The engine must emit the same order: SETTINGS, WINDOW_UPDATE, HEADERS,
/// SETTINGS-ACK.
#[test]
fn h2_live_headers_ride_the_preface_flight() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let addr = listener.local_addr().expect("server address");
    let cap = Arc::new(Mutex::new(Capture {
        preface: Vec::new(),
        settings: Vec::new(),
        conn_window_delta: None,
        stream_ids: Vec::new(),
        stream_priorities: Vec::new(),
        request_headers: Vec::new(),
        frame_order: Vec::new(),
    }));
    let server = serve(listener, Arc::clone(&cap), 1, false);

    let cfg = ClientConfig {
        tls: TlsConfig { danger_accept_invalid_certs: true, ..TlsConfig::default() },
        ..ClientConfig::default()
    };
    let mut client = Client::new(cfg).expect("client builds");
    let url = Url::parse(&format!("https://127.0.0.1:{}/chrome-ref/h2-probe.html", addr.port()))
        .unwrap();
    let (resp, _chain) = client.fetch(Request::get(url)).expect("h2 fetch must succeed");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, RESPONSE_BODY);

    let _ = server.join();

    let c = cap.lock().unwrap();
    assert_eq!(
        c.frame_order,
        vec![
            "SETTINGS".to_string(),
            "WINDOW_UPDATE".to_string(),
            "HEADERS(stream=1)".to_string(),
            "SETTINGS_ACK".to_string(),
        ],
        "the request HEADERS ride the preface flight; the server SETTINGS is ACKed without an extra RTT"
    );
}

/// A server may pack its preface SETTINGS with other frames in one segment.
/// The client writes its request HEADERS in the preface flight, then its pump
/// ACKs the coalesced SETTINGS before the response reader consumes frames,
/// and the request completes normally.
///
/// The PING that shares the segment is answered by the response reader (the
/// pump stops at the server's SETTINGS — it cannot read further ahead
/// without blocking), so its ACK lands after the HEADERS.
#[test]
fn h2_live_coalesced_settings_acked_after_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let addr = listener.local_addr().expect("server address");
    let cap = Arc::new(Mutex::new(Capture {
        preface: Vec::new(),
        settings: Vec::new(),
        conn_window_delta: None,
        stream_ids: Vec::new(),
        stream_priorities: Vec::new(),
        request_headers: Vec::new(),
        frame_order: Vec::new(),
    }));
    let server = serve(listener, Arc::clone(&cap), 1, true);

    let cfg = ClientConfig {
        tls: TlsConfig { danger_accept_invalid_certs: true, ..TlsConfig::default() },
        ..ClientConfig::default()
    };
    let mut client = Client::new(cfg).expect("client builds");
    let url = Url::parse(&format!("https://127.0.0.1:{}/a", addr.port())).unwrap();
    let (resp, _chain) = client.fetch(Request::get(url)).expect("h2 fetch must succeed");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, RESPONSE_BODY);

    let _ = server.join();

    let c = cap.lock().unwrap();
    let ack_at = c
        .frame_order
        .iter()
        .position(|f| f == "SETTINGS_ACK")
        .expect("client ACKed the server's SETTINGS");
    let headers_at = c
        .frame_order
        .iter()
        .position(|f| f.starts_with("HEADERS"))
        .expect("client sent its request HEADERS");
    assert!(
        headers_at < ack_at,
        "the first HEADERS (index {headers_at}) must precede the SETTINGS-ACK (index {ack_at}): {:?}",
        c.frame_order
    );
    assert_eq!(
        c.frame_order,
        vec![
            "SETTINGS".to_string(),
            "WINDOW_UPDATE".to_string(),
            "HEADERS(stream=1)".to_string(),
            "SETTINGS_ACK".to_string(),
            "PING_ACK".to_string(),
        ],
        "HEADERS ride the preface flight; coalesced SETTINGS are ACKed by the pump; the PING is answered by the response reader"
    );
}

// ---- KYVELIX-W181A: 103 Early Hints over live TLS h2 ------------------------

/// The Link headers the fixture Early Hints server sends before its 200.
const EARLY_HINT_LINKS: &[&str] = &[
    "</app.js>; rel=preload; as=script",
    "</w.css>; rel=preload; as=style, </cdn.example>; rel=preconnect",
];

/// A minimal Early Hints origin: SETTINGS, then on the request HEADERS it
/// writes a `103` interim response carrying `Link` headers, and only then the
/// final `200` + DATA. One TCP flush per response group, exactly like a real
/// Early Hints server that wants the hints to arrive before the final head.
fn h2_early_hints_server(
    mut tls: StreamOwned<ServerConnection, TcpStream>,
    cap: Arc<Mutex<Capture>>,
    expected: usize,
) {
    let server_settings = Frame {
        header: FrameHeader { length: 0, frame_type: FrameType::Settings, flags: 0, stream_id: 0 },
        payload: FramePayload::Settings {
            settings: vec![Setting { id: SettingId::InitialWindowSize, value: 65535 }],
            ack: false,
        },
    };
    server_settings.write_to(&mut tls).ok();
    tls.flush().ok();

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
            FramePayload::Settings { ack: false, .. } => {
                cap.lock().unwrap().frame_order.push("SETTINGS".into());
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
            FramePayload::Settings { ack: true, .. } => {
                cap.lock().unwrap().frame_order.push("SETTINGS_ACK".into());
            }
            FramePayload::Headers { header_block: _, .. } => {
                let sid = frame.header.stream_id;
                {
                    let mut c = cap.lock().unwrap();
                    c.stream_ids.push(sid);
                    c.frame_order.push(format!("HEADERS(stream={sid})"));
                }

                // 1) The interim response: `:status 103` + the Link headers.
                let mut interim = vec![(":status".to_string(), "103".to_string())];
                for link in EARLY_HINT_LINKS {
                    interim.push(("link".to_string(), (*link).to_string()));
                }
                let block = encoder.encode(&interim);
                let h103 = Frame {
                    header: FrameHeader {
                        length: 0,
                        frame_type: FrameType::Headers,
                        flags: flags::HEADERS_END_HEADERS,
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
                h103.write_to(&mut tls).ok();
                tls.flush().ok();

                // 2) The final response: `:status 200` + DATA with END_STREAM.
                let resp_headers = vec![
                    (":status".to_string(), "200".to_string()),
                    ("content-type".to_string(), "text/plain".to_string()),
                    ("content-length".to_string(), RESPONSE_BODY.len().to_string()),
                ];
                let block = encoder.encode(&resp_headers);
                let h200 = Frame {
                    header: FrameHeader {
                        length: 0,
                        frame_type: FrameType::Headers,
                        flags: flags::HEADERS_END_HEADERS,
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
                h200.write_to(&mut tls).ok();
                let d = Frame {
                    header: FrameHeader {
                        length: 0,
                        frame_type: FrameType::Data,
                        flags: flags::DATA_END_STREAM,
                        stream_id: sid,
                    },
                    payload: FramePayload::Data {
                        data: RESPONSE_BODY.to_vec(),
                        padded: false,
                        end_stream: true,
                    },
                };
                d.write_to(&mut tls).ok();
                tls.flush().ok();

                if cap.lock().unwrap().stream_ids.len() >= expected {
                    drain_inflight(&mut tls, &cap);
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
}

fn serve_early_hints(
    listener: TcpListener,
    cap: Arc<Mutex<Capture>>,
    expected: usize,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let Ok((stream, _)) = listener.accept() else { return };
        let conn = match ServerConnection::new(Arc::new(server_config())) {
            Ok(c) => c,
            Err(_) => return,
        };
        h2_early_hints_server(StreamOwned::new(conn, stream), cap, expected);
    })
}

/// The full Early Hints path over a live TLS h2 connection: the origin sends a
/// `103` interim response with `Link: rel=preload/preconnect` headers before
/// its final `200`. The final response must come back intact, and the interim
/// response must be surfaced to the caller (the CDP
/// `Network.responseReceivedEarlyHints` hook) instead of being mistaken for it.
#[test]
fn h2_live_early_hints_103_then_200() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let addr = listener.local_addr().expect("server address");
    let cap = Arc::new(Mutex::new(Capture {
        preface: Vec::new(),
        settings: Vec::new(),
        conn_window_delta: None,
        stream_ids: Vec::new(),
        stream_priorities: Vec::new(),
        request_headers: Vec::new(),
        frame_order: Vec::new(),
    }));
    let server = serve_early_hints(listener, Arc::clone(&cap), 1);

    // Danger mode: the fixture server uses a self-signed certificate.
    let cfg = ClientConfig {
        tls: TlsConfig { danger_accept_invalid_certs: true, ..TlsConfig::default() },
        ..ClientConfig::default()
    };
    let mut client = Client::new(cfg).expect("client builds");
    let url = Url::parse(&format!("https://127.0.0.1:{}/early-hints.html", addr.port())).unwrap();

    let (resp, _chain) = client.fetch(Request::get(url)).expect("h2 fetch must succeed");

    // The FINAL response is what the caller gets — the 103 is not the answer.
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, RESPONSE_BODY);
    assert_eq!(resp.header("content-type"), Some("text/plain"));
    // ... and the interim headers never leak into it.
    assert_eq!(resp.header("link"), None);

    let _ = server.join();

    // The negotiated path really was h2.
    let c = cap.lock().unwrap();
    assert_eq!(c.preface, CONNECTION_PREFACE.to_vec(), "client sent the h2 connection preface");
    assert_eq!(c.stream_ids, vec![1]);

    // The interim response is queued for the caller, in arrival order.
    let hints = client.take_early_hints();
    assert_eq!(hints.len(), 1, "one 103 interim response recorded");
    assert_eq!(hints[0].status, 103);
    // Both Link fields parsed: 3 links (preload, preload, preconnect).
    assert_eq!(hints[0].links.len(), 3);
    assert_eq!(hints[0].links[0].target, "/app.js");
    assert!(hints[0].links[0].is_preload());
    assert_eq!(hints[0].links[0].as_dest.as_deref(), Some("script"));
    assert_eq!(hints[0].links[1].target, "/w.css");
    assert!(hints[0].links[1].is_preload());
    assert_eq!(hints[0].links[1].as_dest.as_deref(), Some("style"));
    assert_eq!(hints[0].links[2].target, "/cdn.example");
    assert!(hints[0].links[2].is_preconnect());
    assert_eq!(hints[0].preloads().count(), 2);
    assert_eq!(hints[0].preconnects().count(), 1);
    // The interim headers stay available verbatim.
    assert_eq!(hints[0].headers.get_all("link").len(), 2);
    // Drained: a second take is empty.
    assert!(client.take_early_hints().is_empty());
}
