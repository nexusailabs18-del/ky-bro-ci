//! Live HTTP/3 end-to-end verification over the BoringSSL-backed quinn-glue
//! QUIC session path (Wave 92A).
//!
//! Two independent proofs, both against real H3 servers on the public internet:
//!
//! 1. **Handshake + H3 round-trip.** A local UDP relay on 127.0.0.1 forwards to
//!    the real server while recording the first client->server datagram. The
//!    client is `QuicTransportImpl` with `QuicConfig::default()` (ALPN `h3`),
//!    so under `--features quinn-glue` the BoringSSL `BslClientConfig` molds
//!    the hello. A full H3 exchange — client control stream + SETTINGS, request
//!    bidi stream + HEADERS, server control + QPACK streams, response
//!    HEADERS/DATA — proves the QUIC handshake completed, the transport
//!    parameters were accepted, and 1-RTT keys work.
//!
//! 2. **Wire capture == molded ClientHello.** The recorded handshake datagrams'
//!    Initial packets are decrypted with RFC 9001 §5.2 keys derived from each
//!    packet's DCID (header protection stripped per §5.4) and the CRYPTO frames
//!    are reassembled by offset — the ~1.7 KB Chrome 131 hello does not fit in
//!    one 1200-byte Initial. The reassembled hello is then asserted to be the
//!    Chrome 131 persona: every deterministic field byte-equal to
//!    `molded_quic_client_hello(Some(host))` (suites, extension order, groups,
//!    sigalgs, ALPN, SNI, the QUIC transport parameters) plus matching JA3/JA4.
//!    The inherently random fields (`client_random`, `key_share` keys,
//!    ECH-GREASE payload) are excluded: the wire hello and a freshly molded
//!    hello come from two independent handshakes, so they can never be
//!    byte-equal as whole messages.
//!
//! The relay is used because `QuicTransportImpl::connect(host, port)` would set
//! the SNI to the relay's IP literal and fail certificate verification;
//! `endpoint().connect(relay_addr, host)` keeps the real host as SNI while the
//! relay still sees every byte the client puts on the wire.
//!
//! ```text
//! cargo run -p net --example h3_live --features quinn-glue   # BoringSSL QUIC
//! cargo run -p net --example h3_live                        # rustls QUIC
//! ```
//!
//! ## `active_connection_id_limit` (W198A)
//!
//! quinn-proto's client `CidQueue::LEN` is a hard-coded 5 with no
//! configuration knob, while the captured Chrome 131 persona advertises
//! `active_connection_id_limit = 8`. A server that honours the limit
//! literally (nghttp2.org does) issues more outstanding NEW_CONNECTION_IDs
//! than quinn can hold and the connection dies with
//! `CONNECTION_ID_LIMIT_ERROR`. `QuicConfig::default()` therefore clamps the
//! advertised limit to quinn's real capacity — one byte of the ext-57
//! transport parameters, no fingerprint change (JA3/JA4 hash the extension
//! *list*, not its contents). See
//! [`net::h3::quic::QUINN_REMOTE_CID_LIMIT`].

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use net::h3::qpack::{QpackDecoder, QpackEncoder};
use net::h3::quic::{QuicConfig, QuicConnectionImpl, QuicTransportImpl};
use net::h3::quic_hello::molded_quic_client_hello;
use net::h3::session::{H3Frame, H3StreamType, Settings};
use net::QuicTransport;
use tokio::net::UdpSocket;
use tokio::time::timeout;

/// Chrome 131's UA string (the one the `fp` persona emits).
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// A live H3 server to exercise, plus the expected response status.
struct Server {
    host: &'static str,
    path: &'static str,
    expected: u16,
    /// Set when a failure here is a *known, documented* engine gap rather than
    /// a regression. The failure is still printed in full, but it does not fail
    /// the run — otherwise one known gap would mask a real regression on
    /// another server.
    known_gap: Option<&'static str>,
}

/// Real H3 servers (all confirmed to advertise `alt-svc: h3=":443"`).
const SERVERS: &[Server] = &[
    Server {
        host: "www.cloudflare.com",
        path: "/",
        expected: 200,
        known_gap: None,
    },
    Server {
        host: "nghttp2.org",
        path: "/",
        expected: 200,
        // W198A: fixed. The advertised `active_connection_id_limit` is now
        // clamped to quinn's remote-CID capacity (5, not the captured 8), so
        // nghttp2's up-front CID issuance fits the client queue. Kept as
        // `None` so any future regression here fails the run.
        known_gap: None,
    },
    Server {
        host: "www.google.com",
        path: "/",
        expected: 200,
        known_gap: None,
    },
    Server {
        host: "cloudflare.com",
        path: "/",
        expected: 301,
        known_gap: None,
    },
];

/// Cap on the handshake datagrams the relay records (the ClientHello flight is
/// 2-3 Initials; the cap only bounds memory if a peer never completes).
const MAX_HANDSHAKE_DATAGRAMS: usize = 32;

/// QUIC v1 initial salt (RFC 9001 §5.2).
const QUIC_V1_SALT: [u8; 20] = [
    0x38, 0x76, 0x2c, 0xf7, 0xf5, 0x59, 0x34, 0xb3, 0x4d, 0x17, 0x9a, 0xe6, 0xa4, 0xc8, 0x0c, 0xad, 0xcc, 0xbb,
    0x7f, 0x0a,
];

#[tokio::main]
async fn main() {
    // Heartbeat: proves the runtime's timer + scheduler are alive.
    tokio::spawn(async {
        let mut n = 0u32;
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            n += 1;
            eprintln!("        [hb] tick {n}");
        }
    });

    let only: Vec<String> = std::env::args().skip(1).collect();
    let mut failures = Vec::new();
    let mut known_gaps = Vec::new();
    for server in SERVERS {
        let (host, path, expected) = (server.host, server.path, server.expected);
        if !only.is_empty() && !only.iter().any(|o| o == host) {
            continue;
        }
        println!("\n=== {host}{path} (expect {expected}) ===");
        if let Some(gap) = server.known_gap {
            println!("  note known gap: {gap}");
        }
        let t0 = Instant::now();
        match run_one(host, path, expected).await {
            Ok(()) => println!("  OK  {host}{path} ({:.1}s)", t0.elapsed().as_secs_f32()),
            Err(e) => {
                println!("  ERR {host}{path}: {e} ({:.1}s)", t0.elapsed().as_secs_f32());
                match server.known_gap {
                    Some(gap) => known_gaps.push(format!("{host}: {e}\n      known gap: {gap}")),
                    None => failures.push(format!("{host}: {e}")),
                }
            }
        }
    }
    if !known_gaps.is_empty() {
        eprintln!("\n{} known gap(s):", known_gaps.len());
        for f in &known_gaps {
            eprintln!("  - {f}");
        }
    }
    if !failures.is_empty() {
        eprintln!("\n{} server(s) failed:", failures.len());
        for f in &failures {
            eprintln!("  - {f}");
        }
        std::process::exit(1);
    }
    println!("\nall live H3 checks passed");
}

// ---------------------------------------------------------------------------
// Relay
// ---------------------------------------------------------------------------

/// Bind a UDP relay that forwards to `server` and records the client's
/// handshake datagrams: every client->server datagram whose first packet is a
/// long-header QUIC v1 packet (the Initial/Handshake flight carrying the
/// ClientHello). Recording stops on its own — once the handshake completes the
/// client sends only short-header packets.
///
/// The socket is bound to `0.0.0.0:0`, **not** `127.0.0.1`: a loopback source
/// address is dropped by real anycast servers (and often by the egress path),
/// so the relay must present the host's routable address to the server.
async fn spawn_relay(server: SocketAddr, handshake_datagrams: Arc<Mutex<Vec<Vec<u8>>>>) -> SocketAddr {
    let socket = UdpSocket::bind("0.0.0.0:0").await.expect("relay bind");
    let relay_addr = socket.local_addr().expect("relay local_addr");
    // The client must reach the relay on loopback.
    let client_facing = match relay_addr {
        SocketAddr::V4(_) => SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), relay_addr.port()),
        SocketAddr::V6(_) => SocketAddr::new(std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), relay_addr.port()),
    };
    tokio::spawn(async move {
        let mut client: Option<SocketAddr> = None;
        let mut buf = vec![0u8; 64 * 1024];
        let mut c2s = 0usize;
        let mut s2c = 0usize;
        loop {
            let Ok((n, from)) = socket.recv_from(&mut buf).await else { continue };
            if client.is_none() {
                client = Some(from);
            }
            let to = if Some(from) == client {
                c2s += 1;
                if c2s <= 3 || c2s % 20 == 0 {
                    eprintln!("        [relay] c->s datagram #{c2s}: {n} bytes");
                }
                // Long header + QUIC v1: still inside the handshake flight.
                if n >= 7 && buf[0] & 0x80 != 0 && u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) == 1 {
                    let mut recorded = handshake_datagrams.lock().unwrap();
                    if recorded.len() < MAX_HANDSHAKE_DATAGRAMS {
                        recorded.push(buf[..n].to_vec());
                    }
                }
                server
            } else {
                s2c += 1;
                if s2c <= 3 || s2c % 20 == 0 {
                    eprintln!("        [relay] s->c datagram #{s2c}: {n} bytes");
                }
                client.unwrap()
            };
            let _ = socket.send_to(&buf[..n], to).await;
        }
    });
    client_facing
}

async fn resolve(host: &str, port: u16) -> Result<SocketAddr, String> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("DNS {host}: {e}"))?
        .collect();
    addrs
        .into_iter()
        .find(|a| a.is_ipv4())
        .ok_or_else(|| format!("no IPv4 address for {host}"))
}

// ---------------------------------------------------------------------------
// One server: connect, H3 GET, wire capture
// ---------------------------------------------------------------------------

async fn run_one(host: &str, path: &str, expected_status: u16) -> Result<(), String> {
    let server_addr = resolve(host, 443).await?;
    println!("  server {server_addr}");

    let captured = Arc::new(Mutex::new(Vec::new()));
    let relay_addr = spawn_relay(server_addr, captured.clone()).await;
    println!("  relay  {relay_addr}");

    eprintln!("        [trace] building transport");
    let transport = QuicTransportImpl::new(QuicConfig::default()).map_err(|e| format!("transport: {e}"))?;
    eprintln!("        [trace] transport built, connecting");
    let connecting = transport
        .endpoint()
        .connect(relay_addr, host)
        .map_err(|e| format!("connect: {e}"))?;
    eprintln!("        [trace] awaiting handshake (20s budget)");
    let conn = match timeout(Duration::from_secs(20), connecting).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => return Err(format!("QUIC handshake: {e}")),
        Err(_) => {
            eprintln!("        [trace] handshake budget expired");
            // Diagnose: decrypt the captured Initials and compare with the
            // molded hello, so a server-side rejection is actionable.
            let datagrams = captured.lock().unwrap().clone();
            println!("  wire  {} handshake datagram(s) recorded", datagrams.len());
            match initial_crypto_stream(&datagrams) {
                Ok(crypto) => {
                    println!("  CRYPTO stream reassembled: {} bytes", crypto.len());
                    println!("        first 48: {}", hex(&crypto[..crypto.len().min(48)]));
                    if let Ok(molded) = molded_quic_client_hello(Some(host)) {
                        println!("        molded hello: {} bytes", molded.len());
                        println!("        molded first 48: {}", hex(&molded[..molded.len().min(48)]));
                        if let Err(e) = assert_persona_match(&crypto, &molded, host) {
                            println!("        persona mismatch: {e}");
                        }
                    }
                }
                Err(e) => println!("  CRYPTO reassembly failed: {e}"),
            }
            return Err("QUIC handshake timed out".to_string());
        }
    };
    eprintln!("        [trace] handshake complete");
    println!("  QUIC handshake complete");

    // --- ALPN ---------------------------------------------------------------
    // `QuicConnectionImpl::negotiated_alpn` downcasts quinn's opaque
    // `handshake_data()` to whichever crypto backend built the session.
    let qconn = QuicConnectionImpl::new(conn);
    let alpn = qconn
        .negotiated_alpn()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_else(|| "<none>".to_string());
    println!("  ALPN  {alpn}");
    assert_eq!(alpn, "h3", "negotiated ALPN must be h3");

    // --- H3 request/response ------------------------------------------------
    let (status, headers, body) = h3_get(qconn.connection(), host, path).await?;
    println!("  H3    {status}, {} headers, {} body bytes", headers.len(), body.len());
    for (n, v) in &headers {
        if n == "alt-svc" || n == "server" || n == "content-type" {
            println!("        {n}: {v}");
        }
    }
    assert_eq!(status, expected_status, "unexpected :status");
    assert!(!body.is_empty() || expected_status == 301, "empty response body");

    // --- Wire capture == molded ClientHello ---------------------------------
    let datagrams = captured.lock().unwrap().clone();
    println!(
        "  wire  {} handshake datagram(s), first {} bytes",
        datagrams.len(),
        datagrams.first().map_or(0, |d| d.len())
    );

    let wire = initial_crypto_stream(&datagrams)?;
    let molded = molded_quic_client_hello(Some(host)).map_err(|e| format!("mold hello: {e}"))?;
    println!("  CRYPTO stream {} bytes, molded hello {} bytes", wire.len(), molded.len());
    assert_persona_match(&wire, &molded, host)?;

    qconn.connection().close(0u32.into(), b"w92a done");
    Ok(())
}

// ---------------------------------------------------------------------------
// Minimal HTTP/3 client exchange
// ---------------------------------------------------------------------------

/// Map any quinn stream/connection error into the example's `String` error type.
fn qerr<E: std::fmt::Display>(e: E) -> String {
    format!("QUIC: {e}")
}

/// Read from `stream` until `deadline`, accumulating into `buf`.
async fn drain_until(
    stream: &mut quinn::RecvStream,
    buf: &mut Vec<u8>,
    deadline: Instant,
) {
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        match timeout(remaining, stream.read(&mut chunk)).await {
            Ok(Ok(Some(n))) => {
                buf.extend_from_slice(&chunk[..n]);
                if n == 0 {
                    return;
                }
            }
            _ => return,
        }
    }
}

/// Drive one H3 GET and return `(:status, headers, body)`.
///
/// Streams involved (RFC 9114):
///   * client uni  — stream type `0x00` (control) + SETTINGS, left open so the
///     SETTINGS ack can still be written;
///   * client bidi  — the request: HEADERS frame, then `finish()`;
///   * server uni   — `0x00` control (SETTINGS) and `0x02` QPACK encoder;
///   * server bidi  — the response: HEADERS + DATA frames.
async fn h3_get(conn: &quinn::Connection, host: &str, path: &str) -> Result<(u16, Vec<(String, String)>, Vec<u8>), String> {
    // --- client control stream: type + SETTINGS -----------------------------
    let mut ctrl = conn.open_uni().await.map_err(qerr)?;
    let mut settings_frame = Vec::new();
    H3Frame::Settings {
        settings: Settings::chrome_defaults().to_settings_vec(),
    }
    .encode(&mut settings_frame);
    let mut ctrl_buf = vec![H3StreamType::Control as u8];
    ctrl_buf.extend_from_slice(&settings_frame);
    ctrl.write_all(&ctrl_buf).await.map_err(qerr)?;
    // Deliberately NOT finished: the client must still be able to send the
    // SETTINGS acknowledgement for the server's SETTINGS frame.

    // --- request stream ------------------------------------------------------
    let (mut send, mut recv) = conn.open_bi().await.map_err(qerr)?;
    let mut encoder = QpackEncoder::new(0); // Chrome parity: dynamic table off
    let headers = vec![
        (":method".to_string(), "GET".to_string()),
        (":scheme".to_string(), "https".to_string()),
        (":authority".to_string(), host.to_string()),
        (":path".to_string(), path.to_string()),
        ("user-agent".to_string(), USER_AGENT.to_string()),
        ("accept".to_string(), "*/*".to_string()),
    ];
    let block = encoder
        .encode_header_block(&headers)
        .map_err(|e| format!("QPACK encode: {e}"))?;
    let mut frame = Vec::new();
    H3Frame::Headers {
        header_block: block,
        fin: true,
    }
    .encode(&mut frame);
    send.write_all(&frame).await.map_err(qerr)?;
    send.finish().map_err(qerr)?;

    // --- server unidirectional streams --------------------------------------
    // The decoder is sized generously and re-sized from the server's SETTINGS,
    // so a peer that enables its dynamic table still decodes.
    let mut decoder = QpackDecoder::new(64 * 1024);
    let mut qpack_encoder_buf: Vec<u8> = Vec::new();
    let mut saw_control = false;
    let mut accepted = 0;
    while accepted < 4 && !(saw_control && !qpack_encoder_buf.is_empty()) {
        let mut uni = match timeout(Duration::from_secs(5), conn.accept_uni()).await {
            Ok(Ok(s)) => s,
            _ => break, // no further server-initiated unidirectional streams
        };
        accepted += 1;
        let mut type_byte = [0u8; 1];
        let n = match timeout(Duration::from_millis(500), uni.read(&mut type_byte)).await {
            Ok(Ok(Some(n))) => n,
            _ => continue,
        };
        if n != 1 {
            continue;
        }
        match type_byte[0] {
            // Control stream: SETTINGS (+ possibly GOAWAY at the end).
            0x00 => {
                let mut buf = Vec::new();
                drain_until(&mut uni, &mut buf, Instant::now() + Duration::from_millis(1500)).await;
                let mut pos = 0usize;
                while pos < buf.len() {
                    let (frame, used) = match H3Frame::decode(&buf[pos..]) {
                        Ok(f) => f,
                        Err(_) => break, // truncated trailing frame
                    };
                    pos += used;
                    match frame {
                        H3Frame::Settings { settings } => {
                            println!("  server SETTINGS: {} params", settings.len());
                            // Honour the peer's QPACK capacity, then acknowledge.
                            for s in &settings {
                                if s.id == net::h3::SettingId::QpackMaxTableCapacity {
                                    decoder.set_max_dynamic_table_size(s.value as usize);
                                    println!("        qpack_max_table_capacity = {}", s.value);
                                }
                            }
                            let mut ack = Vec::new();
                            H3Frame::Settings { settings: Vec::new() }.encode(&mut ack);
                            ctrl.write_all(&ack).await.map_err(qerr)?;
                        }
                        H3Frame::GoAway { stream_id } => {
                            println!("  server GOAWAY (stream {stream_id})");
                        }
                        _ => {}
                    }
                }
                saw_control = true;
            }
            // QPACK encoder stream: carries the peer's dynamic-table inserts.
            0x02 => {
                drain_until(&mut uni, &mut qpack_encoder_buf, Instant::now() + Duration::from_millis(1500)).await;
            }
            // QPACK decoder stream (we never send instructions; drain it).
            0x03 => {
                tokio::spawn(async move {
                    let mut sink = Vec::new();
                    drain_until(&mut uni, &mut sink, Instant::now() + Duration::from_secs(2)).await;
                });
            }
            other => println!("  server uni stream type {other:#04x} (ignored)"),
        }
    }
    if !saw_control {
        return Err("server never opened an H3 control stream".into());
    }
    println!("  server uni streams accepted: {accepted}");

    // --- response ------------------------------------------------------------
    let resp = timeout(Duration::from_secs(30), recv.read_to_end(4 * 1024 * 1024))
        .await
        .map_err(|_| "response timed out".to_string())?
        .map_err(qerr)?;

    // Feed the peer's dynamic-table inserts before decoding the response
    // headers (the decoder must know every referenced entry).
    if !qpack_encoder_buf.is_empty() {
        println!("  QPACK encoder stream: {} instruction bytes", qpack_encoder_buf.len());
        decoder
            .process_encoder_stream(&qpack_encoder_buf)
            .map_err(|e| format!("QPACK encoder stream: {e}"))?;
    }

    let mut status = 0u16;
    let mut resp_headers = Vec::new();
    let mut body = Vec::new();
    let mut pos = 0usize;
    while pos < resp.len() {
        let (frame, used) = H3Frame::decode(&resp[pos..]).map_err(|e| format!("response frame: {e}"))?;
        pos += used;
        match frame {
            H3Frame::Headers { header_block, .. } => {
                let (decoded, blocked) = decoder
                    .decode_header_block(&header_block, 0)
                    .map_err(|e| format!("QPACK decode: {e}"))?;
                if let Some(ric) = blocked {
                    return Err(format!("response headers blocked on Required Insert Count {ric}"));
                }
                for (name, value) in decoded {
                    if name == ":status" {
                        status = value.parse().map_err(|_| format!("bad :status {value:?}"))?;
                    } else {
                        resp_headers.push((name, value));
                    }
                }
            }
            H3Frame::Data { data, .. } => body.extend_from_slice(&data),
            _ => {}
        }
    }
    Ok((status, resp_headers, body))
}

// ---------------------------------------------------------------------------
// Wire capture: reassemble the client's initial-level CRYPTO stream
// ---------------------------------------------------------------------------

/// Reassemble the client's initial-encryption-level CRYPTO stream from every
/// recorded handshake datagram.
///
/// The Chrome 131 hello is ~1.7 KB, so it does not fit in one 1200-byte Initial
/// packet: quinn fragments it across Initials (and retransmits). Walk every
/// Initial packet in every recorded datagram, decrypt with the RFC 9001 §5.2
/// keys derived from that packet's DCID (header protection stripped per §5.4),
/// and concatenate the CRYPTO frames by offset — skipping ranges already
/// reassembled, because a retransmitted Initial repeats earlier offsets.
fn initial_crypto_stream(datagrams: &[Vec<u8>]) -> Result<Vec<u8>, String> {
    let mut crypto: Vec<u8> = Vec::new();
    // RFC 9001 §5.2: the initial keys are derived from the DCID of the client's
    // *first* Initial and never change afterwards. quinn's client later switches
    // the DCID to a server-issued CID (the server demuxes by CID but keeps the
    // initial keys), so every Initial of the connection is decrypted with that
    // first DCID. A Retry restarts the flight with a fresh DCID — and the
    // client's first post-Retry Initial is the one carrying the Retry token.
    let mut initial_dcid: Option<Vec<u8>> = None;
    for datagram in datagrams {
        let mut pos = 0usize;
        while pos + 7 <= datagram.len() {
            let first = datagram[pos];
            if first & 0x80 == 0 {
                // Short header: the handshake flight is over (a datagram may
                // coalesce a long-header packet with 1-RTT ones).
                break;
            }
            let long_type = (first & 0x30) >> 4; // 0 = Initial
            let version = u32::from_be_bytes([datagram[pos + 1], datagram[pos + 2], datagram[pos + 3], datagram[pos + 4]]);
            let dcid_len = datagram[pos + 5] as usize;
            let dcid_end = pos + 6 + dcid_len;
            if dcid_end + 1 > datagram.len() {
                return Err("truncated DCID".into());
            }
            let dcid = &datagram[pos + 6..dcid_end];
            let scid_len = datagram[dcid_end] as usize;
            let mut p = dcid_end + 1 + scid_len;
            if p > datagram.len() {
                return Err("truncated SCID".into());
            }
            let mut token_len = 0u64;
            if long_type == 0 {
                let (t, used) = varint(&datagram[p..])?;
                token_len = t;
                p += used + t as usize;
                if p > datagram.len() {
                    return Err("truncated Initial token".into());
                }
            }
            let (payload_len, used) = varint(&datagram[p..])?;
            p += used;
            let payload_end = (p + payload_len as usize).min(datagram.len());
            let packet = &datagram[pos..payload_end];

            if long_type == 0 && version == 1 {
                if initial_dcid.is_none() || token_len > 0 {
                    initial_dcid = Some(dcid.to_vec());
                }
                let keys_dcid = initial_dcid.as_deref().unwrap_or(dcid);
                for (offset, data) in decrypt_initial_crypto(packet, keys_dcid)? {
                    let off = offset as usize;
                    if off + data.len() <= crypto.len() {
                        continue; // retransmission of a range we already hold
                    }
                    if off > crypto.len() {
                        return Err(format!("CRYPTO gap: offset {off} > {} reassembled", crypto.len()));
                    }
                    crypto.extend_from_slice(&data[crypto.len() - off..]);
                }
            }
            if payload_end <= pos {
                break; // zero-length or truncated payload: nothing more to walk
            }
            if payload_end >= datagram.len() {
                break;
            }
            pos = payload_end;
        }
    }
    if crypto.is_empty() {
        return Err("no Initial packet carrying a CRYPTO frame".into());
    }
    Ok(crypto)
}

/// RFC 9001 §5.4 header-protection removal + §5.2 initial keys, then parse the
/// CRYPTO frames out of the decrypted packet payload.
///
/// Returns `(offset, data)` per CRYPTO frame (RFC 9000 §19.6): a hello larger
/// than one Initial packet is fragmented, so the frames are reassembled by
/// offset across packets.
fn decrypt_initial_crypto(packet: &[u8], dcid: &[u8]) -> Result<Vec<(u64, Vec<u8>)>, String> {
    // Re-walk the long header to find the packet-number offset.
    let dcid_len = packet[5] as usize;
    let mut p = 6 + dcid_len;
    let scid_len = packet[p] as usize;
    p += 1 + scid_len;
    let (token_len, used) = varint(&packet[p..])?;
    p += used + token_len as usize;
    let (_len, used) = varint(&packet[p..])?;
    p += used;
    let pn_offset = p;

    let (key, iv, hp) = initial_client_keys(dcid);

    // --- header protection (RFC 9001 §5.4.1) -------------------------------
    let sample_start = pn_offset + 4;
    if sample_start + 16 > packet.len() {
        return Err("packet too short for a header-protection sample".into());
    }
    let hp_key = ring::aead::quic::HeaderProtectionKey::new(&ring::aead::quic::AES_128, &hp)
        .map_err(|_| "header protection key".to_string())?;
    let mask = hp_key
        .new_mask(&packet[sample_start..sample_start + 16])
        .map_err(|_| "header protection mask".to_string())?;

    // Long header: the low 4 bits of the first byte are protected.
    // The AEAD AAD is the unprotected header = everything before the packet
    // number, followed by the `pn_len` unmasked packet-number bytes (RFC 9001
    // §5.4 + §A.2: `header_len = pn_offset + pn_len`). The 4 bytes at
    // `pn_offset` are the *protected* packet-number field and must NOT be
    // part of the AAD — including them (and then appending the unmasked pn on
    // top) made every AEAD open fail with "wrong keys?".
    let mut header = packet[..pn_offset].to_vec();
    header[0] ^= mask[0] & 0x0f;
    let pn_len = ((header[0] & 0x03) + 1) as usize;
    let mut pn = [0u8; 4];
    for i in 0..pn_len {
        pn[i] = packet[pn_offset + i] ^ mask[1 + i];
    }
    header.extend_from_slice(&pn[..pn_len]);

    // --- AEAD open (RFC 9001 §5.3) ------------------------------------------
    let mut nonce = iv;
    let n = nonce.len();
    for i in 0..pn_len {
        nonce[n - pn_len + i] ^= pn[i];
    }
    let ciphertext = &packet[pn_offset + pn_len..];
    if ciphertext.len() < 16 {
        return Err("Initial packet has no room for an AEAD tag".into());
    }
    let mut buf = ciphertext.to_vec();
    let opening = ring::aead::LessSafeKey::new(
        ring::aead::UnboundKey::new(&ring::aead::AES_128_GCM, &key).map_err(|_| "initial key".to_string())?,
    );
    let plaintext = opening
        .open_in_place(
            ring::aead::Nonce::assume_unique_for_key(nonce),
            ring::aead::Aad::from(header.as_slice()),
            &mut buf,
        )
        .map_err(|_| "Initial packet AEAD open failed (wrong keys?)".to_string())?;

    // --- frames (RFC 9000 §19) ----------------------------------------------
    // Every frame type has its own layout: PADDING/PING/HANDSHAKE_DONE carry no
    // fields at all, ACK carries a range list, and only CRYPTO is
    // Type | Offset | Length | Data. Treating "everything else" as
    // Type | Length | payload silently mis-parses PING (whose next byte is the
    // *following* frame's type) and desynchronises the whole walk.
    let mut frames: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut pos = 0usize;
    while pos < plaintext.len() {
        let (frame_type, used) = varint(&plaintext[pos..])?;
        pos += used;
        match frame_type {
            0x00 => continue, // PADDING: no fields
            0x01 => continue, // PING: no fields
            0x02 | 0x03 => {
                // ACK / ACK_ECN: LargestAcked, AckDelay, AckRangeCount,
                // FirstAckRange, then (Gap, AckRangeLength) per range, and for
                // ECN three extra counters.
                let (_largest, used) = varint(&plaintext[pos..])?;
                pos += used;
                let (_delay, used) = varint(&plaintext[pos..])?;
                pos += used;
                let (ranges, used) = varint(&plaintext[pos..])?;
                pos += used;
                let (_first, used) = varint(&plaintext[pos..])?;
                pos += used;
                for _ in 0..ranges {
                    let (_gap, used) = varint(&plaintext[pos..])?;
                    pos += used;
                    let (_len, used) = varint(&plaintext[pos..])?;
                    pos += used;
                }
                if frame_type == 0x03 {
                    for _ in 0..3 {
                        let (_ect, used) = varint(&plaintext[pos..])?;
                        pos += used;
                    }
                }
            }
            0x06 => {
                // CRYPTO: Offset | Length | Data (RFC 9000 §19.6).
                let (offset, used) = varint(&plaintext[pos..])?;
                pos += used;
                let (len, used) = varint(&plaintext[pos..])?;
                pos += used;
                let end = pos + len as usize;
                if end > plaintext.len() {
                    return Err("CRYPTO frame overruns the decrypted payload".into());
                }
                frames.push((offset, plaintext[pos..end].to_vec()));
                pos = end;
            }
            0x10 => {
                // RETIRE_CONNECTION_ID: Sequence Number.
                let (_seq, used) = varint(&plaintext[pos..])?;
                pos += used;
            }
            0x11 => {
                // NEW_CONNECTION_ID: Sequence | RetirePriorTo | Length | CID | Token(128-bit).
                let (_seq, used) = varint(&plaintext[pos..])?;
                pos += used;
                let (_rpt, used) = varint(&plaintext[pos..])?;
                pos += used;
                let (cid_len, used) = varint(&plaintext[pos..])?;
                pos += used;
                pos += cid_len as usize + 16;
                if pos > plaintext.len() {
                    return Err("NEW_CONNECTION_ID overruns the decrypted payload".into());
                }
            }
            0x12 => pos += 8, // PATH_RESPONSE: 8-byte data
            0x1c | 0x1d => {
                // CONNECTION_CLOSE (transport / application): Error Code,
                // Frame Type, Reason Phrase Length | Reason Phrase.
                let (_err, used) = varint(&plaintext[pos..])?;
                pos += used;
                let (_ftype, used) = varint(&plaintext[pos..])?;
                pos += used;
                let (rlen, used) = varint(&plaintext[pos..])?;
                pos += used;
                pos += rlen as usize;
                if pos > plaintext.len() {
                    return Err("CONNECTION_CLOSE overruns the decrypted payload".into());
                }
            }
            0x1e => continue, // HANDSHAKE_DONE: no fields
            other => return Err(format!("unexpected frame type {other:#04x} in an Initial packet")),
        }
    }
    Ok(frames)
}

/// RFC 9001 §8.1: the `quic_transport_parameters` extension type.
const EXT_QUIC_TRANSPORT_PARAMETERS: u16 = 57;

/// Assert the reassembled wire hello *is* the Chrome 131 persona.
///
/// The wire hello and a freshly molded hello come from two independent
/// BoringSSL handshakes, so the inherently random fields — `client_random`, the
/// `key_share` public keys, the ECH-GREASE payload — can never be byte-equal,
/// and the hello is fragmented across Initial packets. What must match is the
/// persona itself: every deterministic field, byte for byte, plus the JA3/JA4
/// fingerprints the `fp` linter grades.
fn assert_persona_match(wire: &[u8], molded: &[u8], host: &str) -> Result<(), String> {
    let w = boringssl::ClientHello::parse(wire).map_err(|e| format!("parse wire hello: {e}"))?;
    let m = boringssl::ClientHello::parse(molded).map_err(|e| format!("parse molded hello: {e}"))?;

    let mut diffs: Vec<String> = Vec::new();
    macro_rules! same {
        ($field:literal, $a:expr, $b:expr) => {
            if $a != $b {
                diffs.push(format!("{}: {:?} != {:?}", $field, $a, $b));
            }
        };
    }
    same!("client_version", w.client_version, m.client_version);
    same!("session_id", w.session_id, m.session_id);
    same!("cipher_suites", w.cipher_suites, m.cipher_suites);
    same!("compression_methods", w.compression_methods, m.compression_methods);
    same!(
        "extension order",
        w.extensions.iter().map(|e| e.ext_type).collect::<Vec<_>>(),
        m.extensions.iter().map(|e| e.ext_type).collect::<Vec<_>>()
    );
    same!("supported_groups", w.supported_groups(), m.supported_groups());
    same!("signature_algorithms", w.signature_algorithms(), m.signature_algorithms());
    same!("alpn", w.alpn(), m.alpn());
    same!("key_share_groups", w.key_share_groups(), m.key_share_groups());
    same!("psk_modes", w.psk_key_exchange_modes(), m.psk_key_exchange_modes());
    same!(
        "cert_compression",
        w.cert_compression_algorithms(),
        m.cert_compression_algorithms()
    );
    same!("server_names", w.server_names(), m.server_names());
    same!("supported_versions", w.supported_versions(), m.supported_versions());
    same!(
        "quic_transport_parameters",
        w.extension(EXT_QUIC_TRANSPORT_PARAMETERS).map(|e| e.data.clone()),
        m.extension(EXT_QUIC_TRANSPORT_PARAMETERS).map(|e| e.data.clone())
    );
    let (w_ja3, w_ja3_md5) = boringssl::ja3(&w);
    let (m_ja3, m_ja3_md5) = boringssl::ja3(&m);
    same!("ja3", w_ja3, m_ja3);
    same!("ja3 md5", w_ja3_md5, m_ja3_md5);
    same!("ja4", boringssl::ja4(&w), boringssl::ja4(&m));

    if !diffs.is_empty() {
        return Err(format!(
            "wire hello is not the Chrome 131 persona ({} field(s) differ): {}",
            diffs.len(),
            diffs.join("; ")
        ));
    }
    println!("  wire hello == Chrome 131 persona for SNI {host:?} (ja3 {w_ja3_md5}, ja4 {})", boringssl::ja4(&w));
    Ok(())
}

/// RFC 9001 §5.2 initial keys for the client side: `(quic key, quic iv, quic hp)`.
fn initial_client_keys(dcid: &[u8]) -> ([u8; 16], [u8; 12], [u8; 16]) {
    let initial_secret = hkdf_extract(&QUIC_V1_SALT, dcid);
    let client_secret = hkdf_expand_label(&initial_secret, b"client in", b"", 32);
    let key = hkdf_expand_label(&client_secret, b"quic key", b"", 16);
    let iv = hkdf_expand_label(&client_secret, b"quic iv", b"", 12);
    let hp = hkdf_expand_label(&client_secret, b"quic hp", b"", 16);
    let mut k = [0u8; 16];
    let mut i = [0u8; 12];
    let mut h = [0u8; 16];
    k.copy_from_slice(&key);
    i.copy_from_slice(&iv);
    h.copy_from_slice(&hp);
    (k, i, h)
}

// --- HKDF-SHA256 / HKDF-Expand-Label (RFC 5869 + RFC 8446 §7.1) -------------

fn hkdf_extract(salt: &[u8], ikm: &[u8]) -> [u8; 32] {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, salt);
    let tag = ring::hmac::sign(&key, ikm);
    let mut out = [0u8; 32];
    out.copy_from_slice(tag.as_ref());
    out
}

fn hkdf_expand(prk: &[u8], info: &[u8], len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut prev: Vec<u8> = Vec::new();
    let mut counter: u8 = 1;
    while out.len() < len {
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, prk);
        let mut msg = Vec::with_capacity(prev.len() + info.len() + 1);
        msg.extend_from_slice(&prev);
        msg.extend_from_slice(info);
        msg.push(counter);
        let tag = ring::hmac::sign(&key, &msg);
        prev = tag.as_ref().to_vec();
        out.extend_from_slice(&prev);
        counter = counter.wrapping_add(1);
    }
    out.truncate(len);
    out
}

fn hkdf_expand_label(secret: &[u8], label: &[u8], context: &[u8], len: u16) -> Vec<u8> {
    let mut info = Vec::with_capacity(2 + 1 + 6 + label.len() + 1 + context.len());
    info.extend_from_slice(&len.to_be_bytes());
    info.push((6 + label.len()) as u8);
    info.extend_from_slice(b"tls13 ");
    info.extend_from_slice(label);
    info.push(context.len() as u8);
    info.extend_from_slice(context);
    hkdf_expand(secret, &info, len as usize)
}

// ---------------------------------------------------------------------------
// QUIC variable-length integer (RFC 9000 §16)
// ---------------------------------------------------------------------------

fn varint(data: &[u8]) -> Result<(u64, usize), String> {
    if data.is_empty() {
        return Err("varint: unexpected EOF".into());
    }
    let first = data[0];
    let len = 1usize << (first >> 6);
    if data.len() < len {
        return Err("varint: truncated".into());
    }
    let mut value = (first & 0x3F) as u64;
    for &b in &data[1..len] {
        value = (value << 8) | b as u64;
    }
    Ok((value, len))
}

/// Lowercase hex rendering for diagnostics.
fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from_digit((b >> 4) as u32, 16).unwrap());
        s.push(char::from_digit((b & 0x0f) as u32, 16).unwrap());
    }
    s
}