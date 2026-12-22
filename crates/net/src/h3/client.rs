//! HTTP/3 client round-trip over [`QuicTransportImpl`] — the transport that
//! backs the `Alt-Svc` upgrade in [`crate::client`].
//!
//! This is deliberately a *thin* layer: it opens one QUIC connection, runs the
//! RFC 9114 control/request/QPACK stream dance, and hands back an ordinary
//! [`crate::h1::Response`] so every caller above it (redirects, cookies, cache,
//! CDP) stays protocol-agnostic.
//!
//! Connection reuse is **not** implemented here: each call opens a fresh QUIC
//! connection. That keeps the fallback story trivial (a failed H3 attempt
//! leaves nothing behind) at the cost of one handshake per H3 request. Pooling
//! is the obvious follow-up and needs a shared QPACK decoder + a background
//! uni-stream acceptor, so it is deliberately out of scope for the first wiring.
//!
//! Under `--features quinn-glue` the ClientHello is molded by BoringSSL from
//! the `fp` persona ([`crate::h3::quic_hello`]), exactly like the TCP path —
//! that is a property of `QuicTransportImpl::new`, not of this module.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::time::{timeout, Instant as TokioInstant};

use crate::error::NetError;
use crate::h1::Response;
use crate::h3::qpack::{QpackDecoder, QpackEncoder};
use crate::h3::quic::{QuicConnectionImpl, QuicTransport, QuicTransportImpl};
use crate::h3::session::{H3Frame, H3Request, H3Response, H3StreamType, Settings};
use crate::headers::Headers;

/// Hard cap on a buffered H3 response body. The h1/h2 paths buffer too; this
/// only exists so a hostile server cannot make us allocate without bound.
const MAX_H3_BODY: usize = 64 * 1024 * 1024;

/// How long to wait for the next server-initiated unidirectional stream.
/// How long to wait for a server uni stream to appear.
const UNI_ACCEPT_TIMEOUT: Duration = Duration::from_millis(500);

/// Quiet window for a server uni stream: how long to keep reading once the
/// peer stops sending. The control/QPACK payload lands in the first flight,
/// so this is generous; it replaces waiting for a FIN that never comes.
const UNI_QUIET: Duration = Duration::from_millis(120);

/// Overall cap on reading one server uni stream.
const UNI_DRAIN_TIMEOUT: Duration = Duration::from_millis(1_500);

/// Upper bound on server uni streams we inspect before giving up. Servers
/// open control + QPACK encoder + QPACK decoder, and may add GREASE streams
/// (RFC 9114 §7.2.6) on top, so this is deliberately generous.
const MAX_SERVER_UNI_STREAMS: usize = 8;

/// Stage trace for the H3 exchange, enabled with `KYVELIX_H3_TRACE=1`.
///
/// The upgrade is advisory and its failures are swallowed by the caller, so
/// without this the only symptom of a broken H3 path is "the request was
/// slow and quietly fell back to TCP". One env var, no cost when unset.
/// KYVELIX-W502A: cache the trace env flag once (was `env::var_os` per stage).
fn trace_enabled() -> bool {
    crate::envcfg::env().h3_trace
}

fn trace(stage: &str) {
    if trace_enabled() {
        eprintln!("[h3] {stage}");
    }
}

/// What one H3 round-trip produced, plus the transport-level facts a caller
/// needs to prove the connection really was QUIC.
#[derive(Debug, Clone)]
pub struct H3Outcome {
    /// The response, already normalised to the h1 shape.
    pub response: Response,
    /// Negotiated ALPN on the QUIC connection — always `h3` on success.
    pub alpn: Option<String>,
    /// Local UDP socket address the QUIC endpoint bound (proof of UDP, not TCP).
    pub local_udp: Option<SocketAddr>,
    /// The peer's UDP address — the QUIC equivalent of a TCP peer address,
    /// and the address the datagrams actually went to.
    pub remote_udp: Option<SocketAddr>,
    /// quinn's RTT estimate — a QUIC-only concept, `None` on the TCP paths.
    pub rtt: Option<Duration>,
    /// quinn's congestion window in bytes.
    pub cwnd: Option<u64>,
}

/// Hop-by-hop headers that must never be forwarded onto an H3 request
/// (RFC 9114 §4.2 — HTTP/3 has no `Connection` header at all).
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-connection",
    "transfer-encoding",
    "upgrade",
    "te",
    "trailer",
    "host",
];

/// Build the H3 request for `req`, rewriting the authority to the alternative
/// service we are actually connecting to.
pub fn h3_request_for(
    req: &crate::h1::Request,
    connect_host: &str,
    connect_port: u16,
) -> H3Request {
    let mut url = req.url.clone();
    // `set_port`/`set_host` only fail on cannot-be-a-base URLs, which the
    // client rejects long before this point.
    let _ = url.set_port(Some(connect_port));
    if !connect_host.eq_ignore_ascii_case(req.url.host_str().unwrap_or_default()) {
        let _ = url.set_host(Some(connect_host));
    }

    let mut headers: Vec<(String, String)> = Vec::with_capacity(req.headers.len() + 1);
    for (name, value) in req.headers.iter() {
        if HOP_BY_HOP.iter().any(|h| name.eq_ignore_ascii_case(h)) {
            continue;
        }
        // RFC 9114 §4.2: field names MUST be lowercase on the wire. The h1
        // parser preserves the casing the server used, so normalise here.
        headers.push((name.to_ascii_lowercase(), value.to_string()));
    }
    // KYVELIX-W150A: `Sec-Fetch-*`, spliced in at Chrome's wire position (right
    // after `accept`) and lowercased for the h3 wire. A no-op unless the caller
    // attached `Request::fetch_metadata`.
    if let Some(meta) = &req.fetch_metadata {
        headers = crate::fetch_metadata::splice(&headers, meta, true);
    }
    // KYVELIX-W205A: `Referer`, spliced in after the `sec-fetch-*` group
    // (Chrome's wire position) and lowercased for the h3 wire. A no-op unless
    // the caller attached `Request::referrer`, and a caller-set `referer` is
    // never duplicated or overridden.
    headers = crate::referrer::splice(
        &headers,
        req.referrer.as_ref(),
        req.referrer_policy,
        &url,
        true,
    );
    if !req.body.is_empty()
        && !headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case("content-length"))
    {
        headers.push(("content-length".to_string(), req.body.len().to_string()));
    }

    let mut out = H3Request::new(req.method.clone(), url);
    out.headers = headers;
    // KYVELIX-W519A: one copy into a shared `Bytes`; the pool worker and the
    // frame encoder then share it by refcount instead of cloning per hop.
    out.body = if req.body.is_empty() {
        bytes::Bytes::new()
    } else {
        bytes::Bytes::copy_from_slice(&req.body)
    };
    out
}

/// The canonical reason phrase for the status codes a scraper actually meets.
///
/// HTTP/3 removed the reason phrase from the wire (RFC 9114 §4.3.1), but the
/// crate's [`Response`] is h1-shaped and downstream consumers (HAR export, CDP
/// `Network.responseReceived`, logs) read `reason`. Synthesising the canonical
/// phrase keeps the H3 path indistinguishable from h1/h2 for them; unknown
/// codes stay empty rather than being guessed at.
fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Content Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        418 => "I'm a teapot",
        421 => "Misdirected Request",
        425 => "Too Early",
        426 => "Upgrade Required",
        428 => "Precondition Required",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        451 => "Unavailable For Legal Reasons",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        _ => "",
    }
}

/// Normalise an [`H3Response`] into the crate's ordinary [`Response`].
pub fn to_h1_response(resp: H3Response) -> Response {
    let mut headers = Headers::new();
    for (name, value) in resp.headers {
        // Hop-by-hop headers have no meaning on a wire protocol that has no
        // connection-level header block.
        if HOP_BY_HOP.iter().any(|h| name.eq_ignore_ascii_case(h)) {
            continue;
        }
        headers.append(name, value);
    }
    Response {
        reason: reason_phrase(resp.status).to_string(),
        status: resp.status,
        http_minor: 3,
        headers,
        body: resp.body,
        // QUIC connections are not pooled by `client::ConnPool`.
        keep_alive: false,
    }
}

/// Drive one H3 request/response exchange over a fresh QUIC connection.
///
/// `addr` is the resolved address of `server_name`'s alternative service;
/// `server_name` is what goes in the SNI (and must match the certificate).
pub async fn h3_roundtrip(
    transport: &QuicTransportImpl,
    addr: SocketAddr,
    server_name: &str,
    req: &H3Request,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> Result<H3Outcome, NetError> {
    // --- QUIC handshake ------------------------------------------------------
    if trace_enabled() {
        trace(&format!("h3_roundtrip: connecting to {server_name}@{addr}"));
    }
    let connecting = transport
        .endpoint()
        .connect(addr, server_name)
        .map_err(|e| NetError::Quic(format!("H3 connect {server_name}@{addr}: {e}")))?;
    trace("h3_roundtrip: handshake in flight");
    let conn = match timeout(connect_timeout, connecting).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            return Err(NetError::Quic(format!(
                "H3 handshake {server_name}@{addr} failed: {e}"
            )));
        }
        Err(_) => {
            return Err(NetError::Quic(format!(
                "H3 handshake {server_name}@{addr} timed out after {connect_timeout:?}"
            )));
        }
    };
    trace("h3_roundtrip: handshake complete");

    // --- ALPN: the connection is only usable as H3 ---------------------------
    let qconn = QuicConnectionImpl::new(conn.clone());
    let alpn = qconn
        .negotiated_alpn()
        .map(|b| String::from_utf8_lossy(&b).into_owned());
    match alpn.as_deref() {
        Some("h3") => {}
        other => {
            conn.close(0u32.into(), b"not h3");
            return Err(NetError::Quic(format!(
                "QUIC connection to {server_name} negotiated {other:?}, not h3"
            )));
        }
    }

    let result = exchange(&conn, req, io_timeout).await;
    // Read the stats before closing: they are the QUIC-vs-TCP proof.
    let stats = conn.stats();
    // The endpoint's bound socket carries the real local UDP port (quinn's
    // `Connection::local_ip` deliberately exposes the IP only).
    let local_udp = transport.endpoint().local_addr().ok();
    let outcome = match result {
        Ok(response) => Ok(H3Outcome {
            response,
            alpn,
            local_udp,
            remote_udp: Some(conn.remote_address()),
            rtt: Some(stats.path.rtt),
            cwnd: Some(stats.path.cwnd),
        }),
        Err(e) => Err(e),
    };
    conn.close(0u32.into(), b"done");
    outcome
}

/// The RFC 9114 stream dance: client control + request, server control/QPACK
/// streams, then the response frames off the request stream.
async fn exchange(
    conn: &quinn::Connection,
    req: &H3Request,
    io_timeout: Duration,
) -> Result<Response, NetError> {
    trace("exchange: open control stream");
    // --- client control stream: stream type byte + SETTINGS -----------------
    // Deliberately NOT finished: the SETTINGS acknowledgement for the peer's
    // SETTINGS still has to go out on it.
    let mut ctrl = open_uni(conn, io_timeout).await?;
    let mut ctrl_buf = vec![H3StreamType::Control as u8];
    H3Frame::Settings {
        settings: Settings::chrome_defaults().to_settings_vec(),
    }
    .encode(&mut ctrl_buf);
    // Every write is bounded: a peer that stops granting flow control must not
    // be able to hang the caller forever (the TCP path has socket timeouts).
    timeout(io_timeout, ctrl.write_all(&ctrl_buf))
        .await
        .map_err(|_| NetError::Quic("H3 control stream write timed out".into()))?
        .map_err(|e| NetError::Quic(format!("H3 control stream write: {e}")))?;

    // --- request stream ------------------------------------------------------
    trace("exchange: open request stream");
    let (mut send, mut recv) = open_bi(conn, io_timeout).await?;
    let mut encoder = QpackEncoder::new(0); // Chrome parity: dynamic table off
    let header_block = req
        .build_header_block(&mut encoder)
        .map_err(|e| NetError::MalformedHttp(format!("H3 QPACK encode: {e}")))?;
    let mut frame = Vec::new();
    H3Frame::Headers {
        header_block,
        fin: req.body.is_empty(),
    }
    .encode(&mut frame);
    if trace_enabled() {
        trace(&format!("exchange: write {} header bytes", frame.len()));
    }
    timeout(io_timeout, send.write_all(&frame))
        .await
        .map_err(|_| NetError::Quic("H3 request write timed out".into()))?
        .map_err(|e| NetError::Quic(format!("H3 request write: {e}")))?;
    if !req.body.is_empty() {
        // KYVELIX-W519A: write the DATA frame header + shared body slice
        // directly (no body clone, no intermediate frame buffer copy).
        let mut hdr = Vec::with_capacity(16);
        crate::h3::session::encode_data_header(req.body.len(), &mut hdr);
        timeout(io_timeout, send.write_all(&hdr))
            .await
            .map_err(|_| NetError::Quic("H3 request body write timed out".into()))?
            .map_err(|e| NetError::Quic(format!("H3 request body write: {e}")))?;
        timeout(io_timeout, send.write_all(&req.body))
            .await
            .map_err(|_| NetError::Quic("H3 request body write timed out".into()))?
            .map_err(|e| NetError::Quic(format!("H3 request body write: {e}")))?;
    }
    send.finish()
        .map_err(|e| NetError::Quic(format!("H3 request finish: {e}")))?;
    trace("exchange: request sent, accepting server uni streams");

    // --- server unidirectional streams --------------------------------------
    // Sized generously, then re-sized from the peer's SETTINGS, so a server
    // that enables its dynamic table still decodes.
    let mut decoder = QpackDecoder::new(64 * 1024);
    let mut qpack_encoder_buf: Vec<u8> = Vec::new();
    let mut saw_control = false;
    let mut accepted = 0usize;
    while accepted < MAX_SERVER_UNI_STREAMS && !(saw_control && !qpack_encoder_buf.is_empty()) {
        let mut uni = match timeout(UNI_ACCEPT_TIMEOUT, conn.accept_uni()).await {
            Ok(Ok(s)) => s,
            _ => break, // no further server-initiated unidirectional streams
        };
        accepted += 1;
        let mut type_byte = [0u8; 1];
        let n = match timeout(UNI_ACCEPT_TIMEOUT, uni.read(&mut type_byte)).await {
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
                read_available(
                    &mut uni,
                    &mut buf,
                    UNI_QUIET,
                    TokioInstant::now() + UNI_DRAIN_TIMEOUT,
                )
                .await;
                let mut pos = 0usize;
                while pos < buf.len() {
                    let (frame, used) = match H3Frame::decode(&buf[pos..]) {
                        Ok(f) => f,
                        Err(_) => break, // truncated trailing frame
                    };
                    pos += used;
                    match frame {
                        H3Frame::Settings { settings } => {
                            // Honour the peer's QPACK capacity, then acknowledge.
                            for s in &settings {
                                if s.id == crate::h3::SettingId::QpackMaxTableCapacity {
                                    decoder.set_max_dynamic_table_size(s.value as usize);
                                }
                            }
                            let mut ack = Vec::new();
                            H3Frame::Settings {
                                settings: Vec::new(),
                            }
                            .encode(&mut ack);
                            let _ = ctrl.write_all(&ack).await;
                        }
                        H3Frame::GoAway { .. } => {}
                        _ => {}
                    }
                }
                saw_control = true;
            }
            // QPACK encoder stream: carries the peer's dynamic-table inserts. These
            // must be in hand before the response header block is decoded, and
            // they are sent in the same flight as the response, so the quiet
            // window is what bounds the wait.
            0x02 => {
                read_available(
                    &mut uni,
                    &mut qpack_encoder_buf,
                    UNI_QUIET,
                    TokioInstant::now() + UNI_DRAIN_TIMEOUT,
                )
                .await;
            }
            // QPACK decoder stream: we send no encoder instructions, so there
            // is nothing to read. Dropping the receive side is enough.
            0x03 => {}
            // Server push stream: we never accept pushes, but it is legal for
            // the peer to open one, so drain it instead of failing the request.
            0x01 => {
                let mut sink = Vec::new();
                read_available(
                    &mut uni,
                    &mut sink,
                    UNI_QUIET,
                    TokioInstant::now() + UNI_DRAIN_TIMEOUT,
                )
                .await;
            }
            // GREASE / unknown stream type (RFC 9114 §7.2.6): MUST NOT be
            // treated as an error — drain it and keep going. Cloudflare
            // opens one of these on every connection.
            _ => {
                let mut sink = Vec::new();
                read_available(
                    &mut uni,
                    &mut sink,
                    UNI_QUIET,
                    TokioInstant::now() + UNI_DRAIN_TIMEOUT,
                )
                .await;
            }
        }
    }
    if !saw_control {
        return Err(NetError::Quic(
            "server never opened an H3 control stream".into(),
        ));
    }

    if trace_enabled() {
        trace(&format!(
            "exchange: uni streams done (control={saw_control}, qpack_encoder={} bytes), reading response",
            qpack_encoder_buf.len()
        ));
    }

    // --- response ------------------------------------------------------------
    let raw = timeout(io_timeout, recv.read_to_end(MAX_H3_BODY))
        .await
        .map_err(|_| NetError::Quic(format!("H3 response timed out after {io_timeout:?}")))?
        .map_err(|e| NetError::Quic(format!("H3 response read: {e}")))?;

    // The peer's dynamic-table inserts must be known before the response
    // headers can be decoded.
    if !qpack_encoder_buf.is_empty() {
        decoder
            .process_encoder_stream(&qpack_encoder_buf)
            .map_err(|e| NetError::MalformedHttp(format!("H3 QPACK encoder stream: {e}")))?;
    }

    let mut status = 0u16;
    let mut headers = Vec::new();
    let mut body = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let (frame, used) = H3Frame::decode(&raw[pos..])
            .map_err(|e| NetError::MalformedHttp(format!("H3 response frame: {e}")))?;
        pos += used;
        match frame {
            H3Frame::Headers { header_block, .. } => {
                let (decoded, blocked) = decoder
                    .decode_header_block(&header_block, 0)
                    .map_err(|e| NetError::MalformedHttp(format!("H3 QPACK decode: {e}")))?;
                if let Some(ric) = blocked {
                    return Err(NetError::MalformedHttp(format!(
                        "H3 response headers blocked on Required Insert Count {ric}"
                    )));
                }
                for (name, value) in decoded {
                    if name == ":status" {
                        status = value.parse::<u16>().map_err(|_| {
                            NetError::MalformedHttp(format!("bad H3 :status {value:?}"))
                        })?;
                    } else {
                        headers.push((name, value));
                    }
                }
            }
            H3Frame::Data { data, .. } => body.extend_from_slice(&data),
            _ => {}
        }
    }

    Ok(to_h1_response(H3Response {
        status,
        headers,
        body,
        trailers: None,
    }))
}

async fn open_uni(
    conn: &quinn::Connection,
    io_timeout: Duration,
) -> Result<quinn::SendStream, NetError> {
    timeout(io_timeout, conn.open_uni())
        .await
        .map_err(|_| NetError::Quic("H3 stream open timed out".into()))?
        .map_err(|e| NetError::Quic(format!("H3 open_uni: {e}")))
}

async fn open_bi(
    conn: &quinn::Connection,
    io_timeout: Duration,
) -> Result<(quinn::SendStream, quinn::RecvStream), NetError> {
    timeout(io_timeout, conn.open_bi())
        .await
        .map_err(|_| NetError::Quic("H3 stream open timed out".into()))?
        .map_err(|e| NetError::Quic(format!("H3 open_bi: {e}")))
}

/// Read from `stream` until `deadline`, accumulating into `buf`.
/// Read whatever the peer has already sent, stopping at the first quiet period.
///
/// The server's control and QPACK streams stay open for the whole life of the
/// connection, so waiting for FIN (as [`drain_until`] does) burns the entire
/// timeout on every one of them — that alone cost ~3 s per H3 request. Their
/// payload arrives in the connection's first flight, so a short quiet window
/// captures all of it and returns as soon as the peer stops talking.
async fn read_available(
    stream: &mut quinn::RecvStream,
    buf: &mut Vec<u8>,
    quiet: Duration,
    deadline: TokioInstant,
) {
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let remaining = deadline.saturating_duration_since(TokioInstant::now());
        if remaining.is_zero() {
            return;
        }
        match timeout(remaining.min(quiet), stream.read(&mut chunk)).await {
            // Data, or a zero-length read that is not a FIN: keep going.
            Ok(Ok(Some(n))) if n > 0 => buf.extend_from_slice(&chunk[..n]),
            // FIN, or nothing arrived within the quiet window: done.
            _ => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h1::Request;
    use url::Url;

    fn get(url: &str) -> Request {
        Request::get(Url::parse(url).unwrap())
    }

    #[test]
    fn h3_request_rewrites_authority_and_drops_hop_by_hop() {
        let mut req = get("https://example.com/a?b=1");
        req.headers.append("Accept", "*/*");
        req.headers.append("Host", "example.com");
        req.headers.append("Connection", "keep-alive");
        req.headers.append("Upgrade", "websocket");

        let h3 = h3_request_for(&req, "example.com", 8443);
        assert_eq!(h3.url.as_str(), "https://example.com:8443/a?b=1");
        assert_eq!(h3.method, "GET");
        let names: Vec<&str> = h3.headers.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"accept"), "headers survive the rewrite");
        // RFC 9114 §4.2: field names are lowercase on the H3 wire.
        assert!(
            names.iter().all(|n| n == &n.to_ascii_lowercase()),
            "got {names:?}"
        );
        assert!(!names.iter().any(|n| n.eq_ignore_ascii_case("host")));
        assert!(!names.iter().any(|n| n.eq_ignore_ascii_case("connection")));
        assert!(!names.iter().any(|n| n.eq_ignore_ascii_case("upgrade")));

        // Same host, default port: `Url` normalises the default port away, so
        // the authority the peer sees stays bare (`:authority: example.com`).
        let h3b = h3_request_for(&req, "example.com", 443);
        assert_eq!(h3b.url.as_str(), "https://example.com/a?b=1");
        assert_eq!(h3b.url.port(), None);
    }

    #[test]
    fn h3_request_adds_content_length_for_bodies() {
        let mut req = get("https://example.com/");
        req.method = "POST".into();
        req.body = b"hello".to_vec();
        let h3 = h3_request_for(&req, "example.com", 443);
        let cl = h3
            .headers
            .iter()
            .find(|(n, _)| n == "content-length")
            .map(|(_, v)| v.as_str());
        assert_eq!(cl, Some("5"));
        assert_eq!(&h3.body[..], b"hello");

        // An explicit Content-Length is never duplicated.
        req.headers.append("Content-Length", "5");
        let h3b = h3_request_for(&req, "example.com", 443);
        assert_eq!(
            h3b.headers
                .iter()
                .filter(|(n, _)| n.eq_ignore_ascii_case("content-length"))
                .count(),
            1
        );
    }

    #[test]
    fn to_h1_response_marks_http3_and_drops_hop_by_hop() {
        let resp = H3Response {
            status: 200,
            headers: vec![
                (":status".into(), "200".into()),
                ("content-type".into(), "text/html".into()),
                ("connection".into(), "keep-alive".into()),
                ("alt-svc".into(), "h3=\":443\"".into()),
            ],
            body: b"hi".to_vec(),
            trailers: None,
        };
        let out = to_h1_response(resp);
        assert_eq!(out.status, 200);
        assert_eq!(out.http_minor, 3);
        assert!(!out.keep_alive);
        assert_eq!(out.header("content-type"), Some("text/html"));
        assert_eq!(out.header("alt-svc"), Some("h3=\":443\""));
        assert!(!out.headers.contains("connection"));
    }
}
