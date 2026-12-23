//! HTTP/2 client connection driver (M5 wiring).
//!
//! Drives the frame/HPACK/stream/flow modules over a TLS transport that
//! negotiated ALPN `h2`. On connect it emits the Chrome 131 fingerprint
//! (connection preface + SETTINGS + connection WINDOW_UPDATE); before the
//! first HEADERS it runs a read-pump that waits for the server's initial
//! SETTINGS and ACKs it immediately — Chrome's wire order, where the ACK
//! precedes the first request frame. Each request opens an odd-numbered stream
//! and sends HEADERS with priority embedded in the frame (`has_priority`) plus
//! the RFC 9218 `priority` request header — no standalone PRIORITY frames.
//! Responses are demultiplexed and assembled into the shared
//! [`crate::h1::Response`] so the rest of the engine is protocol agnostic.

use std::collections::{HashMap, VecDeque};
use std::io::Write;
// KYVELIX-W339A: transport-level TTFB recording only.
use std::time::{Duration, Instant};

use crate::client::BodyChunkSink;
use crate::content_encoding::{parse_content_encoding, ContentCoding, StreamingDecoder};
use crate::early_hints::{
    is_interim, EarlyHint, MAX_EARLY_HINTS_PER_CONN, MAX_EARLY_HINTS_PER_STREAM,
};
use crate::error::NetError;
use crate::h1::{Io, Request, Response};
use crate::h2::fingerprint::{
    build_client_preface, chrome_h2_weight_byte, rfc9218_priority_header, H2Profile,
    RequestPriority,
};
use crate::h2::flow::{FlowControl, DEFAULT_INITIAL_WINDOW};
use crate::h2::frames::{
    flags, Frame, FrameHeader, FramePayload, FrameType, Priority, Setting, SettingId,
    CONNECTION_PREFACE,
};
use crate::h2::hpack::{Decoder, Encoder};
use crate::headers::Headers;
use crate::preload::markup_scannable;
use crate::url as urlh;

/// Upper bound on the frames the preface pump reads while waiting for the
/// server's initial SETTINGS, and on the frames it may stash for the response
/// reader. A compliant server sends SETTINGS as its very first frame (RFC 9113
/// §3.4), so this only guards against a peer that floods connection-level
/// frames — or stream frames — before its SETTINGS.
const PUMP_MAX_FRAMES: usize = 64;

/// KYVELIX-W502A: hard ceiling on the stashed-frame queue (the queue grows by
/// doubling from `stash_capacity` up to this before erroring).
const MAX_STASH_FRAMES: usize = 1 << 20;

/// KYVELIX-W300A: streams a batch ([`H2Conn::roundtrip_many`]) may open at
/// once before the peer's SETTINGS_MAX_CONCURRENT_STREAMS has been heard.
/// Chrome's effective per-connection concurrency is of this order, and a peer
/// that never sends SETTINGS is treated as unlimited by the RFC — this keeps
/// a batch from running away on such a connection.
const DEFAULT_BATCH_CONCURRENCY: u32 = 100;

/// KYVELIX-W300A: hard ceiling on batch streams regardless of what the peer
/// advertises — bounds the stash queue and our own stream manager.
const MAX_BATCH_STREAMS: usize = 256;

/// KYVELIX-W300A: one response head of an in-flight batch stream, decoded at
/// ARRIVAL time and queued for that stream's reader.
///
/// HPACK's dynamic table is a CONNECTION-WIDE state machine (RFC 7541 §2.2):
/// a header block may only reference an entry a peer inserted while encoding
/// an EARLIER block, so blocks must be decoded in the order the peer emitted
/// them. A batch writes its requests in send order but the peer completes the
/// streams in ITS order, so a reader that decoded its own head when it got to
/// it would apply the peer's table updates out of order and fail on the first
/// dynamic reference ("invalid static/dynamic index N"). Decoding every
/// foreign head as its frame arrives — and queuing the result — makes the
/// decode order exactly the wire order, which is the emission order.
enum BatchHead {
    /// A decoded head, plus whether its HEADERS frame carried END_STREAM
    /// (no DATA follows) and when it arrived off the wire (W378A: header
    /// timing).
    Head { headers: Vec<(String, String)>, end_stream: bool, arrived: Instant },
    /// The block failed to decode; the stream fails with this message.
    Err(String),
}

/// KYVELIX-W351A: when one stream of a multiplexed batch
/// ([`H2Conn::roundtrip_many`]) got its first byte and when it was ASSEMBLED.
///
/// The batch is concurrent — every request is written before any response is
/// read — so its streams see their first bytes at different instants and
/// become available to the caller at different instants. Recording both per
/// stream is what lets the client attribute each member of a concurrent group
/// its real phase split, and lets a caller measure the overlap instead of
/// assuming it.
///
/// The two numbers are measured differently on purpose:
///
///  * `first_byte` is when this stream's first frame was DECODED off the
///    socket — the peer's own progress, independent of which stream the reader
///    happens to be collecting;
///  * `completed` is when the reader finished assembling this stream's
///    response, which is bounded by the batch's read order (the reader drains
///    one stream at a time, the rest's frames arriving meanwhile). It is
///    "when this response became available to the caller", NOT "when the peer
///    stopped sending" — a distinction that matters for a stream whose peer
///    finished early but was read late.
#[derive(Debug, Clone, Copy)]
pub struct BatchStreamTiming {
    /// The request's index in the slice passed to `roundtrip_many`.
    pub index: usize,
    /// Instant this stream's first response frame was decoded off the socket.
    pub first_byte: Instant,
    /// KYVELIX-W378A: instant this stream's response head was complete.
    pub headers_at: Instant,
    /// Instant this stream's response was fully assembled.
    pub completed: Instant,
}

/// What a connection-level (stream 0) frame turned out to be, for the
/// preface pump's read loop.
enum ConnFrame {
    /// The peer's initial SETTINGS: applied and ACKed.
    ServerSettings,
    /// GOAWAY: the peer is closing the connection.
    GoAway,
    /// Serviced (SETTINGS-ACK of ours, PING answered, WINDOW_UPDATE
    /// applied, or an uninteresting frame): keep reading.
    Other,
}

/// One multiplexed HTTP/2 connection over a TLS transport.
pub struct H2Conn {
    io: Box<dyn Io>,
    profile: H2Profile,
    encoder: Encoder,
    decoder: Decoder,
    flow: FlowControl,
    preface_sent: bool,
    /// Peer-advertised max frame size (governs request DATA chunking).
    peer_max_frame_size: u32,
    /// Our advertised connection receive window (default + preface WINDOW_UPDATE).
    conn_recv_window: i64,
    /// Our advertised per-stream receive window (SETTINGS_INITIAL_WINDOW_SIZE).
    ///
    /// KYVELIX-W747A: this is the TARGET each stream's window is replenished
    /// to; the live per-stream windows live in `stream_recv`.
    stream_target: i64,
    /// KYVELIX-W747A: live per-stream receive windows, `(stream_id, remaining)`.
    ///
    /// A single shared counter (the pre-W747A `stream_recv_window`) credited
    /// every replenishment to whichever stream the reader happened to be
    /// reading, so a stream that never consumed data could have its window
    /// inflated past 2^31 (the peer answers that with RST_STREAM /
    /// FLOW_CONTROL_ERROR) while a stream that did consume was left to stall
    /// at the initial window. In a batch the reader only ever sees its own
    /// stream's DATA, so the accounting has to be per stream. Bounded (see
    /// `account_recv`) and empty on a fresh connection.
    stream_recv: Vec<(u32, i64)>,
    /// Requests sent on this connection; 0 means the next one is the navigation
    /// stream (Chrome gives it HIGHEST priority, later streams MEDIUM).
    requests_sent: u32,
    /// Whether the peer's initial SETTINGS has been read and ACKed. KYVELIX-W387A:
    /// the request HEADERS are written before waiting for it (Chrome writes
    /// preface + SETTINGS + HEADERS in one flight), and
    /// [`H2Conn::await_server_settings`] pumps the already-in-flight SETTINGS
    /// once per connection before response frames are consumed.
    server_settings_seen: bool,
    /// Frames the preface pump read past the peer's SETTINGS. A server may
    /// legally coalesce SETTINGS with other frames in one TCP segment, so the
    /// pump must not drop them: [`H2Conn::next_frame_for`] drains this queue before
    /// touching the socket again.
    pending: VecDeque<Frame>,
    /// KYVELIX-W300A: upper bound on `pending` while a batch read is in
    /// flight. A multiplexed batch can have many streams' frames queued at
    /// once (each response is several frames), so the single-request pump
    /// bound would drop frames and corrupt responses. Restored to
    /// [`PUMP_MAX_FRAMES`] whenever no batch is running.
    stash_capacity: usize,
    /// KYVELIX-W300A: streams with an in-flight batched read
    /// ([`H2Conn::roundtrip_many`]). A frame arriving for one of these
    /// streams is stashed for that stream's reader instead of dropped, which
    /// is what makes multiplexed reads correct. Empty outside a batch, so the
    /// single-request path's foreign-frame behaviour is unchanged.
    active_streams: Vec<u32>,
    /// KYVELIX-W300A: the peer's advertised SETTINGS_MAX_CONCURRENT_STREAMS
    /// (id 3), once its SETTINGS has been applied. Caps how many streams a
    /// batch may open at once; `None` until the peer's SETTINGS arrives.
    peer_max_concurrent: Option<u32>,
    /// KYVELIX-W300A: response heads decoded at arrival time, queued per
    /// stream for that stream's reader (see [`BatchHead`] for why the decode
    /// cannot wait for the reader). Empty outside a batch.
    batch_heads: HashMap<u32, VecDeque<BatchHead>>,
    /// KYVELIX-W300A: partial (END_HEADERS not yet seen) header blocks of
    /// foreign in-flight streams, accumulated until the block completes.
    batch_header_bufs: HashMap<u32, Vec<u8>>,
    goaway: bool,
    /// KYVELIX-W181A: interim (1xx) responses the peer sent before a final one,
    /// as `(stream_id, hint)` in arrival order — Early Hints (RFC 8297). Kept
    /// after the stream is forgotten so a caller can still drain them, and
    /// capped so a long-lived connection cannot grow without bound.
    early_hints: Vec<(u32, EarlyHint)>,
    /// KYVELIX-W339A: when the current round-trip (or batch) started; TTFB is
    /// measured from here to the first byte decoded off the socket.
    rt_start: Instant,
    /// KYVELIX-W339A: transport-level TTFB for the current round-trip (or the
    /// batch's overall first byte), `None` until the first socket byte is
    /// decoded. Drained per stream by
    /// [`H2Conn::take_first_byte_latency`].
    first_byte: Option<Duration>,
    /// KYVELIX-W378A: when the last response head finished parsing.
    last_headers_at: Option<Instant>,
    /// KYVELIX-W351A: when each stream of an in-flight multiplexed batch
    /// decoded its FIRST frame off the socket, as an absolute instant. A
    /// concurrent group's streams arrive interleaved, so the batch's single
    /// `first_byte` cannot be every stream's TTFB — this is what the client
    /// needs to attribute a real first byte to each stream. Cleared at the
    /// start and end of every batch, so it costs nothing outside one.
    batch_stream_first_byte: HashMap<u32, Instant>,
    /// KYVELIX-W351A: per-stream completion record of the last
    /// `roundtrip_many` batch, in request-index order, drained by the client
    /// through [`H2Conn::take_batch_stream_timings`].
    batch_stream_timings: Vec<BatchStreamTiming>,
}

/// KYVELIX-W362A/W378A: decide whether a response head's body can be fed to
/// the preload scanner while it arrives. Plaintext HTML goes straight to the
/// sink; content-encoded HTML (gzip/deflate/br/zstd) is armed with a
/// [`StreamingDecoder`] so decoded markup reaches the scanner mid-download.
/// Anything else (non-HTML, dictionary-coded) leaves the sink unarmed.
fn arm_streaming_scanner<'a>(
    headers: &Headers,
    sink: &mut Option<BodyChunkSink<'a>>,
    scanner_sink: &mut Option<BodyChunkSink<'a>>,
    streaming_decoder: &mut Option<StreamingDecoder>,
) {
    if sink.is_none() || scanner_sink.is_some() || streaming_decoder.is_some() {
        return;
    }
    let content_type_html = headers
        .get("Content-Type")
        .map(|v| {
            let mime = v.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            mime.is_empty() || mime == "text/html" || mime == "application/xhtml+xml"
        })
        .unwrap_or(true);
    if !content_type_html {
        return;
    }
    if let Some(value) = headers.get("Content-Encoding") {
        let codings = parse_content_encoding(value).unwrap_or_default();
        let decodable = codings.iter().any(|c| {
            matches!(
                c,
                ContentCoding::Gzip | ContentCoding::Br | ContentCoding::Zstd | ContentCoding::Deflate
            )
        });
        if decodable {
            // KYVELIX-W387A: the buffered arm leaves the sink unarmed.
            if crate::content_encoding::streaming_decode_enabled() {
                if let Ok(Some(sd)) = StreamingDecoder::new(&codings) {
                    *streaming_decoder = Some(sd);
                    *scanner_sink = sink.take();
                }
            }
            return;
        }
    }
    if markup_scannable(headers) {
        *scanner_sink = sink.take();
    }
}

impl H2Conn {
    /// Wrap a TLS stream that negotiated `h2`. When `preface_sent` is `true`
    /// (0-RTT: the preface was already sent as TLS early data), skips sending
    /// the connection preface, SETTINGS, and connection WINDOW_UPDATE.
    pub fn new(io: Box<dyn Io>, profile: H2Profile, preface_sent: bool) -> Result<Self, NetError> {
        let stream_window = profile.initial_stream_window as i64;
        // After the preface WINDOW_UPDATE our connection receive window is the
        // RFC default (65535) plus the Chrome increment.
        let conn_window =
            DEFAULT_INITIAL_WINDOW as i64 + profile.initial_connection_window_update as i64;
        // The decoder's dynamic-table-size-update limit is the
        // SETTINGS_HEADER_TABLE_SIZE we advertise in our preface
        // (profile.header_table_size = 65536 for Chrome parity). Servers send
        // an update up to that value; the RFC default 4096 would reject it
        // (ERR_INVALID_RESPONSE).
        let advertised_header_table_limit = profile.header_table_size as usize;
        let mut conn = Self {
            io,
            profile,
            encoder: Encoder::new(),
            decoder: {
                let mut d = Decoder::new();
                d.set_advertised_header_table_limit(advertised_header_table_limit);
                d
            },
            // Send windows are seeded with the RFC default (what the peer lets us
            // send before it advertises a larger SETTINGS_INITIAL_WINDOW_SIZE).
            flow: FlowControl::new(DEFAULT_INITIAL_WINDOW, 256),
            preface_sent,
            peer_max_frame_size: 16384,
            conn_recv_window: conn_window,
            stream_target: stream_window,
            stream_recv: Vec::new(),
            requests_sent: 0,
            server_settings_seen: false,
            pending: VecDeque::new(),
            stash_capacity: PUMP_MAX_FRAMES,
            active_streams: Vec::new(),
            peer_max_concurrent: None,
            batch_heads: HashMap::new(),
            batch_header_bufs: HashMap::new(),
            goaway: false,
            early_hints: Vec::new(),
            rt_start: Instant::now(),
            first_byte: None,
            last_headers_at: None,
            batch_stream_first_byte: HashMap::new(),
            batch_stream_timings: Vec::new(),
        };
        if !preface_sent {
            conn.send_preface()?;
        }
        Ok(conn)
    }

    /// KYVELIX-W339A: stash the transport-level TTFB the first time a byte is
    /// decoded off the socket during the current round-trip/batch. Only the
    /// first read counts: later frames belong to the response body.
    fn note_first_byte(&mut self) {
        if self.first_byte.is_none() {
            self.first_byte = Some(self.rt_start.elapsed());
        }
    }

    /// KYVELIX-W339A: take this connection's transport-level TTFB for the
    /// current round-trip (time from round-trip start to the first response
    /// byte decoded off the socket). Draining lets a pooled connection report
    /// one TTFB per request it serves.
    pub fn take_first_byte_latency(&mut self) -> Option<Duration> {
        self.first_byte.take()
    }

    /// KYVELIX-W378A: take the instant the last response's head completed.
    pub fn take_headers_at(&mut self) -> Option<Instant> {
        self.last_headers_at.take()
    }

    /// KYVELIX-W351A: take the last multiplexed batch's per-stream timing
    /// (one [`BatchStreamTiming`] per request, in request-index order).
    ///
    /// A batch's members are answered concurrently by the peer, so this is
    /// the only honest per-stream account of when each one got its first
    /// byte and when it completed. Empty when the last round-trip was not a
    /// batch, so a caller may drain unconditionally.
    pub fn take_batch_stream_timings(&mut self) -> Vec<BatchStreamTiming> {
        std::mem::take(&mut self.batch_stream_timings)
    }

    /// Connection preface + SETTINGS + connection WINDOW_UPDATE (idempotent).
    fn send_preface(&mut self) -> Result<(), NetError> {
        if self.preface_sent {
            return Ok(());
        }
        self.preface_sent = true;
        self.io.write_all(CONNECTION_PREFACE)?;
        for frame in build_client_preface(&self.profile) {
            frame.write_to(&mut self.io)?;
        }
        self.io.flush()?;
        Ok(())
    }

    /// Send `req` on a fresh stream and read back the full response.
    pub fn roundtrip(&mut self, req: &Request) -> Result<Response, NetError> {
        self.send_preface()?;
        // KYVELIX-W387A: write the request FIRST, then pump the server's
        // SETTINGS. The preface and SETTINGS are already on the wire, and the
        // server's SETTINGS is sent unprompted right after its TLS handshake,
        // so it is already in flight — waiting for it before writing HEADERS
        // cost a full RTT on every fresh h2 connection (HN: ~150 ms). Chrome
        // writes preface + SETTINGS + WINDOW_UPDATE + HEADERS in one flight and
        // ACKs the server's SETTINGS when its read pump sees it. The pump below
        // runs with the request already sent, so a coalesced SETTINGS is ACKed
        // before any response frame is consumed while costing no round trip.
        // TTFB starts at request handoff, not at connection setup.
        self.rt_start = Instant::now();
        self.first_byte = None;
        self.last_headers_at = None;
        let stream_id = self.flow.open_stream()?.0;
        let result = self
            .send_request(stream_id, req)
            .and_then(|_| {
                self.await_server_settings();
                self.read_response(stream_id)
            });
        // Drop the finished stream so a long-lived connection does not accumulate
        // idle stream state (the odd-id counter keeps advancing regardless).
        self.flow.streams().forget(stream_id);
        self.trim_after_request();
        result
    }

    /// Send `req` on a fresh stream and read back the full response, streaming
    /// the body to `sink` as each DATA frame arrives (KYVELIX-W354A).
    pub fn roundtrip_with_sink(
        &mut self,
        req: &Request,
        sink: BodyChunkSink<'_>,
    ) -> Result<Response, NetError> {
        self.send_preface()?;
        // KYVELIX-W387A: request first, SETTINGS pump after (see `roundtrip`).
        self.rt_start = Instant::now();
        self.first_byte = None;
        self.last_headers_at = None;
        let stream_id = self.flow.open_stream()?.0;
        let result = self
            .send_request(stream_id, req)
            .and_then(|_| {
                self.await_server_settings();
                self.read_response_with_sink(stream_id, sink)
            });
        self.flow.streams().forget(stream_id);
        self.trim_after_request();
        result
    }

    /// KYVELIX-W300A: whether this connection is still usable — false once the
    /// peer sent GOAWAY (its streams are dying and the socket is on its way
    /// out, so a caller must not pool it).
    pub fn healthy(&self) -> bool {
        !self.goaway
    }

    /// KYVELIX-W475A: release transient per-request/per-batch container
    /// capacity on an idle pooled connection. The HPACK dynamic tables are
    /// protocol state and are kept (only their spare VecDeque capacity is
    /// trimmed); `pending` is only shrunk when empty so stashed frames are
    /// never lost.
    fn trim_after_request(&mut self) {
        if self.pending.is_empty() && self.pending.capacity() > 0 {
            self.pending.shrink_to_fit();
        }
        if self.active_streams.is_empty() && self.active_streams.capacity() > 0 {
            self.active_streams.shrink_to_fit();
        }
        // KYVELIX-W747A: per-stream receive windows are only meaningful while
        // streams are in flight; an idle connection keeps none.
        if self.active_streams.is_empty() && !self.stream_recv.is_empty() {
            self.stream_recv.clear();
        }
        if self.batch_heads.is_empty() && self.batch_heads.capacity() > 0 {
            self.batch_heads.shrink_to_fit();
        }
        if self.batch_header_bufs.is_empty() && self.batch_header_bufs.capacity() > 0 {
            self.batch_header_bufs.shrink_to_fit();
        }
        if self.batch_stream_first_byte.is_empty() && self.batch_stream_first_byte.capacity() > 0 {
            self.batch_stream_first_byte.shrink_to_fit();
        }
        if self.early_hints.is_empty() && self.early_hints.capacity() > 0 {
            self.early_hints.shrink_to_fit();
        }
        if self.batch_stream_timings.is_empty() && self.batch_stream_timings.capacity() > 0 {
            self.batch_stream_timings.shrink_to_fit();
        }
        self.encoder.shrink_if_idle();
        self.decoder.shrink_if_idle();
    }

    /// KYVELIX-W300A: send every request on its own stream, THEN read every
    /// response — Chrome's multiplexed subresource shape over ONE connection.
    ///
    /// The requests are written back-to-back, so the peer receives the whole
    /// batch within roughly one round trip and processes the streams
    /// concurrently; the responses are assembled in send order, each reader
    /// stashing the other streams' frames as they arrive. A batch of N
    /// same-origin subresources therefore costs about one round trip plus the
    /// slowest transfer, instead of N serialized round trips.
    ///
    /// Concurrency is capped by the peer's advertised
    /// SETTINGS_MAX_CONCURRENT_STREAMS (a conservative default before its
    /// SETTINGS arrives) and by our own stream manager, so a batch never
    /// exceeds what the peer promised to serve.
    ///
    /// Per-stream isolation: one stream failing (RST, refused, a dead
    /// connection) fails only that stream's `Result`; the rest of the batch
    /// still completes. A GOAWAY fails every stream still in flight, because
    /// the connection itself is going away.
    ///
    /// Body-carrying requests are the caller's responsibility: a batch whose
    /// bodies exceed the connection's send window would deadlock against the
    /// readers (see [`Client::fetch_many`](crate::Client::fetch_many), which
    /// routes only body-less GET/HEAD requests here).
    pub fn roundtrip_many(&mut self, reqs: &[Request]) -> Vec<Result<Response, NetError>> {
        let refs: Vec<&Request> = reqs.iter().collect();
        self.roundtrip_many_refs(&refs)
    }

    /// KYVELIX-W502A: [`H2Conn::roundtrip_many`] over borrowed requests, so
    /// the shared-h2 driver does not clone every request into a second Vec.
    pub fn roundtrip_many_refs(&mut self, reqs: &[&Request]) -> Vec<Result<Response, NetError>> {
        if reqs.is_empty() {
            return Vec::new();
        }
        // KYVELIX-W339A: the batch's overall TTFB (first byte decoded off the
        // socket), shared by every stream's recorded timing — the multiplexed
        // group is answered by the peer's processing, not per-stream waits.
        self.rt_start = Instant::now();
        self.first_byte = None;
        self.last_headers_at = None;
        // KYVELIX-W351A: per-stream first bytes and completions, drained by
        // [`H2Conn::take_batch_stream_timings`] once the group is done.
        self.batch_stream_first_byte.clear();
        self.batch_stream_timings.clear();
        // Preface + the peer's SETTINGS, once for the whole batch — the same
        // wire order the single-request path produces. A pooled connection
        // has already sent its preface, so this only ever fails on a fresh
        // (dead) socket.
        if let Err(e) = self.send_preface() {
            let msg = format!("h2 batch preface: {e}");
            return (0..reqs.len())
                .map(|_| Err(NetError::MalformedHttp(msg.clone())))
                .collect();
        }
        // KYVELIX-W387A: do NOT wait for server SETTINGS before writing the
        // batch (fresh-connection RTT); the pump runs once the requests are on
        // the wire, below, so the ACK still precedes response consumption.
        // Concurrency cap: the peer's promise once heard, a conservative
        // default otherwise, and never more streams than we can stash for.
        let peer_cap = self.peer_max_concurrent.unwrap_or(DEFAULT_BATCH_CONCURRENCY);
        let limit = (peer_cap as usize)
            .min(MAX_BATCH_STREAMS)
            .min(reqs.len())
            .max(1);
        // Room for every in-flight stream's frames (a response is a handful:
        // HEADERS + CONTINUATIONs + DATA + WINDOW_UPDATEs; 8 per stream has
        // headroom), never below the single-request pump bound.
        self.stash_capacity = limit.saturating_mul(8).max(PUMP_MAX_FRAMES);

        // (stream_id, request index) in send order — the batch drains in this
        // order, which is also Chrome's completion order for same-priority
        // subresources.
        let mut in_flight: Vec<(u32, usize)> = Vec::with_capacity(limit);
        let mut results: Vec<Option<Result<Response, NetError>>> =
            (0..reqs.len()).map(|_| None).collect();
        let mut next_send = 0usize;

        while next_send < reqs.len() || !in_flight.is_empty() {
            // Top up the in-flight set.
            while next_send < reqs.len() && in_flight.len() < limit {
                match self.flow.open_stream() {
                    Ok(sid) => {
                        let id = sid.0;
                        self.active_streams.push(id);
                        in_flight.push((id, next_send));
                        if let Err(e) = self.send_request(id, reqs[next_send]) {
                            // The write failed: this stream is dead, the rest
                            // of the batch is not.
                            results[next_send] = Some(Err(e));
                            self.active_streams.retain(|s| *s != id);
                            self.flow.streams().forget(id);
                            in_flight.retain(|(s, _)| *s != id);
                        }
                        next_send += 1;
                    }
                    // Our own stream cap is reached: drain what is in flight
                    // first, then the loop tops up again.
                    Err(_) => break,
                }
            }
            if in_flight.is_empty() {
                if next_send >= reqs.len() {
                    break;
                }
                // Nothing in flight and no stream openable: the connection
                // cannot make progress.
                results[next_send] = Some(Err(NetError::MalformedHttp(
                    "h2 batch cannot open a stream".into(),
                )));
                break;
            }
            // KYVELIX-W387A: requests are on the wire; now ACK the server's
            // SETTINGS (already in flight) before consuming response frames.
            if !self.server_settings_seen {
                self.await_server_settings();
            }
            // Read the oldest in-flight stream to completion; the other
            // streams' frames are stashed by `next_frame_for` as they arrive.
            let (sid, idx) = in_flight.remove(0);
            let res = self.read_response(sid);
            let completed = Instant::now();
            // KYVELIX-W351A: this stream's own first byte and completion —
            // the peer answers a multiplexed group concurrently, so neither
            // is the batch's first byte nor the batch's completion.
            let first_byte = self
                .batch_stream_first_byte
                .get(&sid)
                .copied()
                .unwrap_or(completed);
            let headers_at = self.take_headers_at().unwrap_or(first_byte);
            self.batch_stream_timings.push(BatchStreamTiming {
                index: idx,
                first_byte,
                headers_at,
                completed,
            });
            self.flow.streams().forget(sid);
            self.active_streams.retain(|s| *s != sid);
            results[idx] = Some(res);
            if self.goaway {
                // The connection is going away: every stream still in flight
                // fails with it (Chrome retries idempotent ones on a fresh
                // connection — the caller's layer, as everywhere else here).
                let msg = "h2 connection sent GOAWAY".to_string();
                for (_, i) in in_flight.drain(..) {
                    if results[i].is_none() {
                        results[i] = Some(Err(NetError::MalformedHttp(msg.clone())));
                    }
                }
                break;
            }
        }

        self.active_streams.clear();
        self.stash_capacity = PUMP_MAX_FRAMES;
        // KYVELIX-W351A: nothing may outlive the batch — a per-stream first
        // byte nobody will pair with a completion would be attributed to the
        // next batch's stream ids (h2 ids are monotonic, but a fresh batch
        // re-uses the connection's `rt_start`).
        self.batch_stream_first_byte.clear();
        // Nothing may outlive the batch: a queued head or a partial block for
        // a stream nobody will read again would corrupt (or leak into) the
        // next single-request round-trip on this connection.
        self.batch_heads.clear();
        self.batch_header_bufs.clear();
        self.trim_after_request();
        results
            .into_iter()
            .map(|r| {
                r.unwrap_or_else(|| {
                    Err(NetError::MalformedHttp(
                        "h2 batch stream never completed".into(),
                    ))
                })
            })
            .collect()
    }

    /// Read frames until the server's initial SETTINGS arrives, then ACK it —
    /// immediately, and therefore BEFORE the first HEADERS of the connection
    /// (Chrome 131 wire order, verified against a live capture in w112a/w113a).
    ///
    /// Runs at most once per connection: the server sends its preface SETTINGS
    /// exactly once, and any later SETTINGS is ACKed lazily by
    /// [`H2Conn::read_response`] exactly as Chrome does.
    ///
    /// Best-effort by design. If the peer never sends its SETTINGS (or the read
    /// fails), the pump returns without ACKing and the request proceeds — the
    /// lazy ACK inside [`H2Conn::read_response`] still answers the SETTINGS
    /// when it shows up. A non-compliant server therefore degrades to the old
    /// behaviour instead of failing the request.
    fn await_server_settings(&mut self) {
        let _ = self.pump_server_settings();
    }

    /// KYVELIX-W446A: bounded pump used while a prewarmed h2 connection waits
    /// for its first navigation. Reads the server's initial SETTINGS and ACKs
    /// it (and, as a side effect of the first `SSL_read`, lets BoringSSL
    /// process any TLS 1.3 `NewSessionTicket` so the session store harvests
    /// it). Returns `true` when the peer's SETTINGS was seen/ACKed (or had
    /// already been seen), `false` on timeout / EOF / GOAWAY / write failure.
    /// The caller bounds the socket read timeout before calling.
    pub(crate) fn prewarm_pump_settings(&mut self) -> bool {
        self.pump_server_settings().unwrap_or(false)
    }

    fn pump_server_settings(&mut self) -> Result<bool, NetError> {
        if self.server_settings_seen {
            return Ok(true);
        }
        for _ in 0..PUMP_MAX_FRAMES {
            let frame = match Frame::decode(&mut self.io) {
                Ok(f) => f,
                // Timeout / EOF / mid-frame tear: fall back to the lazy ACK.
                Err(_) => return Ok(false),
            };
            // KYVELIX-W387A: a connection-level frame (the server's SETTINGS,
            // a PING) is not response data; the TTFB clock belongs to the
            // response stream and is started by the response reader.
            if frame.header.stream_id != 0 {
                // Illegal before the peer's SETTINGS (the server preface comes
                // first), but a server may coalesce frames: stash it so the
                // response reader still sees it, in order.
                self.stash_frame(frame)?;
                continue;
            }
            match self.service_connection_frame(&frame) {
                // The peer's SETTINGS is applied and ACKed — done.
                Ok(ConnFrame::ServerSettings) => return Ok(true),
                // The peer is shutting down; let the response reader report it.
                Ok(ConnFrame::GoAway) => return Ok(false),
                Ok(ConnFrame::Other) => {}
                // The ACK write failed; fall back to the lazy ACK.
                Err(_) => return Ok(false),
            }
        }
        Ok(false)
    }

    /// Queue a frame the preface pump read past the peer's SETTINGS.
    ///
    /// KYVELIX-W502A: the queue grows (doubling up to [`MAX_STASH_FRAMES`])
    /// instead of silently dropping a frame when the initial capacity is
    /// reached; only a pathological peer that exceeds the hard cap gets an
    /// error, which the caller propagates instead of truncating a body.
    fn stash_frame(&mut self, frame: Frame) -> Result<(), NetError> {
        if self.pending.len() >= self.stash_capacity {
            if self.stash_capacity >= MAX_STASH_FRAMES {
                return Err(NetError::MalformedHttp(
                    "h2 pending frame queue overflow".into(),
                ));
            }
            self.stash_capacity = self
                .stash_capacity
                .saturating_mul(2)
                .min(MAX_STASH_FRAMES);
        }
        self.pending.push_back(frame);
        Ok(())
    }

    /// KYVELIX-W300A: next frame belonging to `stream_id` (or to the
    /// connection, stream 0), for the response reader.
    ///
    /// A stashed frame for THIS stream comes first, in arrival order;
    /// connection-level frames surface whenever they arrive (any reader may
    /// service them). A frame for another stream of an in-flight batch is
    /// handled for that stream instead of being dropped — the single-request
    /// path has no active streams, so its foreign frames are drained here
    /// exactly as before:
    ///
    ///  * a **header block** is decoded IMMEDIATELY (HPACK's dynamic table is
    ///    connection-wide, so the decode order must be the wire order — see
    ///    [`BatchHead`]) and queued for that stream's reader;
    ///  * everything else (DATA, RST_STREAM, …) is stashed for that stream's
    ///    reader in arrival order.
    fn next_frame_for(&mut self, stream_id: u32) -> Result<Frame, NetError> {
        loop {
            if let Some(pos) = self
                .pending
                .iter()
                .position(|f| f.header.stream_id == stream_id || f.header.stream_id == 0)
            {
                if let Some(f) = self.pending.remove(pos) {
                    return Ok(f);
                }
            }
            let frame = Frame::decode(&mut self.io)?;
            let frame_sid = frame.header.stream_id;
            // KYVELIX-W339A: a byte arrived off the socket for THIS response (or,
            // in a batch, one of its active streams) — first-decode wins.
            // KYVELIX-W387A: connection-level frames (server SETTINGS, PING,
            // WINDOW_UPDATE) are not response data and must not be charged to
            // the request's TTFB.
            if frame_sid == stream_id || self.active_streams.contains(&frame_sid) {
                self.note_first_byte();
            }
            // KYVELIX-W351A: a concurrent group's streams arrive interleaved,
            // so each stream needs its own first byte. Only recorded while a
            // batch is running (`active_streams` is its marker), and only the
            // first frame for each stream counts.
            if !self.active_streams.is_empty() {
                self.batch_stream_first_byte
                    .entry(frame_sid)
                    .or_insert(Instant::now());
            }
            if frame_sid == stream_id || frame_sid == 0 {
                return Ok(frame);
            }
            if self.active_streams.contains(&frame_sid) {
                let sid = frame_sid;
                match &frame.payload {
                    FramePayload::Headers { header_block, end_stream, end_headers, .. } => {
                        if *end_headers {
                            self.decode_batch_head(sid, header_block, *end_stream);
                        } else {
                            self.batch_header_bufs
                                .entry(sid)
                                .or_default()
                                .extend_from_slice(header_block);
                        }
                    }
                    FramePayload::Continuation { header_block, end_headers } => {
                        let buf = self.batch_header_bufs.entry(sid).or_default();
                        buf.extend_from_slice(header_block);
                        if *end_headers {
                            let block = std::mem::take(buf);
                            self.batch_header_bufs.remove(&sid);
                            self.decode_batch_head(sid, &block, false);
                        }
                    }
                    // DATA and the rest carry no connection-wide state: stash
                    // them for that stream's own reader, in arrival order.
                    _ => {
                        self.stash_frame(frame)?;
                    }
                }
            }
            // Anything else (a stream nobody is reading) is drained, as the
            // single-request driver has always done.
        }
    }

    /// KYVELIX-W300A: decode one foreign stream's completed header block in
    /// wire order and queue it for that stream's reader.
    fn decode_batch_head(&mut self, sid: u32, block: &[u8], end_stream: bool) {
        let head = match self.decoder.decode(block) {
            Ok(headers) => BatchHead::Head { headers, end_stream, arrived: Instant::now() },
            Err(e) => BatchHead::Err(e.to_string()),
        };
        self.batch_heads.entry(sid).or_default().push_back(head);
    }

    /// KYVELIX-W300A: pop the next arrival-decoded head queued for `sid`.
    fn take_batch_head(&mut self, sid: u32) -> Option<BatchHead> {
        let q = self.batch_heads.get_mut(&sid)?;
        let head = q.pop_front();
        if q.is_empty() {
            self.batch_heads.remove(&sid);
        }
        head
    }

    fn send_request(&mut self, stream_id: u32, req: &Request) -> Result<(), NetError> {
        // Pseudo-headers in Chrome wire order: :method :authority :scheme :path.
        let authority = urlh::host_header(&req.url)?;
        let path = urlh::request_target(&req.url);
        let scheme = if urlh::is_secure(&req.url) {
            "https"
        } else {
            "http"
        };
        let mut headers: Vec<(String, String)> = Vec::with_capacity(10);
        headers.push((":method".to_string(), req.method.clone()));
        headers.push((":authority".to_string(), authority));
        headers.push((":scheme".to_string(), scheme.to_string()));
        headers.push((":path".to_string(), path));

        // Regular headers, dropping connection-specific ones and Host (conveyed
        // by :authority). Everything else the caller set is forwarded verbatim.
        let mut has_content_length = false;
        for (name, value) in req.headers.iter() {
            if name.starts_with(':') {
                continue;
            }
            let ln = name.to_ascii_lowercase();
            if matches!(
                ln.as_str(),
                "connection"
                    | "transfer-encoding"
                    | "keep-alive"
                    | "proxy-connection"
                    | "upgrade"
                    | "te"
                    | "host"
            ) {
                continue;
            }
            if ln == "content-length" {
                has_content_length = true;
            }
            // HTTP/2 requires lowercase header field names (RFC 9113 §8.2.1);
            // an uppercase name makes the server RST_STREAM with PROTOCOL_ERROR.
            headers.push((ln.clone(), value.to_string()));
        }
        // KYVELIX-W150A: `Sec-Fetch-*`, spliced in at Chrome's wire position
        // (right after `accept`, before `Accept-Encoding`/`Referer`) and
        // lowercased for the h2 wire. A no-op unless the caller attached
        // `Request::fetch_metadata`.
        if let Some(meta) = &req.fetch_metadata {
            headers = crate::fetch_metadata::splice(&headers, meta, true);
        }
        // KYVELIX-W205A: `Referer`, spliced in after the `sec-fetch-*` group
        // (Chrome's wire position) and lowercased for the h2 wire. A no-op
        // unless the caller attached `Request::referrer`, and a caller-set
        // `referer` is never duplicated or overridden.
        headers = crate::referrer::splice(
            &headers,
            req.referrer.as_ref(),
            req.referrer_policy,
            &req.url,
            true,
        );
        if !req.body.is_empty() && !has_content_length {
            headers.push(("content-length".to_string(), req.body.len().to_string()));
        }
        // Chrome 131 embeds priority in every HEADERS frame (has_priority=true,
        // exclusive, parent_stream_id=0). The weight comes from Chrome's
        // SPDY3→HTTP/2 mapping: the first stream on a connection is the
        // navigation (HIGHEST → wire byte 255), later streams are subresources
        // (MEDIUM → wire byte 219) — both observed live in the w110a capture.
        //
        // KYVELIX-W378A: a caller-supplied `Request::priority` (an HTML
        // `fetchpriority` hint) overrides the heuristic for BOTH the frame
        // weight and the RFC 9218 `priority` request header. A caller that
        // already set a `priority` header keeps it — we never duplicate it.
        let priority = req.priority.unwrap_or(if self.requests_sent == 0 {
            RequestPriority::Highest
        } else {
            RequestPriority::Medium
        });
        if !headers.iter().any(|(n, _)| n == "priority") {
            headers.push((
                "priority".to_string(),
                rfc9218_priority_header(priority).to_string(),
            ));
        }

        let block = self.encoder.encode(&headers);
        let end_stream = req.body.is_empty();
        self.flow
            .prepare_send(stream_id, FrameType::Headers, end_stream, 0)?;
        self.requests_sent += 1;
        let headers_frame = Frame {
            header: FrameHeader {
                length: 0,
                frame_type: FrameType::Headers,
                flags: 0,
                stream_id,
            },
            payload: FramePayload::Headers {
                header_block: block,
                end_stream,
                end_headers: true,
                padded: false,
                priority: Some(Priority {
                    stream_dependency: 0,
                    weight: chrome_h2_weight_byte(priority),
                    exclusive: true,
                }),
            },
        };
        headers_frame.write_to(&mut self.io)?;

        if !req.body.is_empty() {
            self.send_body(stream_id, &req.body)?;
        }
        self.io.flush()?;
        Ok(())
    }

    /// Send a request body as DATA frames, chunked by the peer's max frame size.
    fn send_body(&mut self, stream_id: u32, body: &[u8]) -> Result<(), NetError> {
        let max = self.peer_max_frame_size as usize;
        let mut off = 0;
        while off < body.len() {
            let end = (off + max).min(body.len());
            let chunk = &body[off..end];
            let is_last = end == body.len();
            self.flow
                .prepare_send(stream_id, FrameType::Data, is_last, chunk.len())?;
            let frame = Frame {
                header: FrameHeader {
                    length: 0,
                    frame_type: FrameType::Data,
                    flags: 0,
                    stream_id,
                },
                payload: FramePayload::Data {
                    data: chunk.to_vec(),
                    padded: false,
                    end_stream: is_last,
                },
            };
            frame.write_to(&mut self.io)?;
            off = end;
        }
        Ok(())
    }

    /// Read frames until the target stream reaches END_STREAM, assembling the
    /// response and servicing connection-level frames along the way.
    ///
    /// KYVELIX-W181A: a HEADERS block whose `:status` is 1xx is an *interim*
    /// response (RFC 9110 §15.2 — 103 Early Hints, RFC 8297). It is recorded
    /// via [`H2Conn::record_early_hint`] and the loop keeps reading until the
    /// final head arrives, so `103 …` never becomes the response and its
    /// headers never leak into it.
    fn read_response(&mut self, stream_id: u32) -> Result<Response, NetError> {
        self.read_response_common(stream_id, None)
    }

    /// KYVELIX-W354A: [`H2Conn::read_response`] with the body streamed to
    /// `sink` as each DATA frame arrives — the read half of the preload
    /// scanner's document download over HTTP/2 (`net::preload::PreloadScanner`).
    ///
    /// `sink` sees exactly the DATA payloads `read_response` would buffer, in
    /// wire order; the returned [`Response`] is byte-identical. A body the
    /// scanner cannot read (content-ENCODED, or a content type that is not
    /// markup) is buffered without being fed — see
    /// [`crate::preload::markup_scannable`].
    pub fn read_response_with_sink(
        &mut self,
        stream_id: u32,
        sink: BodyChunkSink<'_>,
    ) -> Result<Response, NetError> {
        self.read_response_common(stream_id, Some(sink))
    }

    fn read_response_common(
        &mut self,
        stream_id: u32,
        mut sink: Option<BodyChunkSink<'_>>,
    ) -> Result<Response, NetError> {
        let mut status: u16 = 0;
        let mut reason = String::new();
        let mut headers = Headers::new();
        let mut body = Vec::new();
        let mut stream_done = false;
        let mut got_headers = false;
        let mut header_buf: Vec<u8> = Vec::new();
        // KYVELIX-W362A: streaming decoder for content-encoded HTML responses.
        let mut streaming_decoder: Option<StreamingDecoder> = None;
        // KYVELIX-W354A: whether to feed the scanner (resolved after headers).
        let mut scanner_sink: Option<BodyChunkSink<'_>> = None;
        // KYVELIX-W378A: instant the final response head completed.
        let mut headers_at: Option<Instant> = None;

        while !stream_done {
            if self.goaway {
                return Err(NetError::MalformedHttp("h2 connection sent GOAWAY".into()));
            }
            // Heads this stream's reader has not consumed yet were decoded at
            // ARRIVAL time (they came in while another stream was being read)
            // — drain them first: a head always precedes the DATA it belongs
            // to, and HPACK order is already baked into the queue.
            while let Some(head) = self.take_batch_head(stream_id) {
                match head {
                    BatchHead::Head { headers: decoded, end_stream, arrived } => {
                        let final_head = self.absorb_response_head(
                            stream_id,
                            &decoded,
                            &mut status,
                            &mut reason,
                            &mut headers,
                        );
                        got_headers |= final_head;
                        if final_head && headers_at.is_none() {
                            headers_at = Some(arrived);
                        }
                        // KYVELIX-W362A/W378A: after headers are absorbed, decide on streaming decode.
                        arm_streaming_scanner(
                            &headers,
                            &mut sink,
                            &mut scanner_sink,
                            &mut streaming_decoder,
                        );
                        if end_stream {
                            stream_done = true;
                        }
                    }
                    BatchHead::Err(msg) => {
                        return Err(NetError::MalformedHttp(format!(
                            "h2 stream {stream_id} response head: {msg}"
                        )));
                    }
                }
            }
            if stream_done {
                break;
            }
            let frame = self.next_frame_for(stream_id)?;

            // Connection-level frames (stream 0).
            if frame.header.stream_id == 0 {
                // `service_connection_frame` applies + ACKs the peer's SETTINGS
                // and answers PINGs; the returned variant only tells the pump
                // whether to stop reading.
                let _ = self.service_connection_frame(&frame)?;
                continue;
            }

            // Frames on other streams never reach this point: `next_frame_for`
            // returns only this stream's frames and connection-level ones,
            // stashing the rest of an in-flight batch for their own readers.
            // The guard stays as a defensive no-op for the single-request
            // path, where a late frame on a forgotten stream is drained.
            if frame.header.stream_id != stream_id {
                continue;
            }

            match &frame.payload {
                FramePayload::Headers {
                    header_block,
                    end_stream,
                    end_headers,
                    ..
                } => {
                    if *end_headers {
                        let decoded = self.decoder.decode(header_block)?;
                        let final_head = self.absorb_response_head(
                            stream_id,
                            &decoded,
                            &mut status,
                            &mut reason,
                            &mut headers,
                        );
                        got_headers |= final_head;
                        if final_head && headers_at.is_none() {
                            headers_at = Some(Instant::now());
                        }
                        // KYVELIX-W362A/W378A: check for streaming decode after additional headers.
                        arm_streaming_scanner(
                            &headers,
                            &mut sink,
                            &mut scanner_sink,
                            &mut streaming_decoder,
                        );
                    } else {
                        header_buf.extend_from_slice(header_block);
                    }
                    if *end_stream {
                        stream_done = true;
                    }
                }
                FramePayload::Continuation {
                    header_block,
                    end_headers,
                } => {
                    header_buf.extend_from_slice(header_block);
                    if *end_headers {
                        let decoded = self.decoder.decode(&header_buf)?;
                        let final_head = self.absorb_response_head(
                            stream_id,
                            &decoded,
                            &mut status,
                            &mut reason,
                            &mut headers,
                        );
                        got_headers |= final_head;
                        if final_head && headers_at.is_none() {
                            headers_at = Some(Instant::now());
                        }
                        header_buf.clear();
                        arm_streaming_scanner(
                            &headers,
                            &mut sink,
                            &mut scanner_sink,
                            &mut streaming_decoder,
                        );
                    }
                }
                FramePayload::Data { data, .. } => {
                    // Feed data to streaming decoder if present, else to scanner sink directly.
                    // KYVELIX-W502A: propagate a streaming decode error instead
                    // of silently feeding the scanner a truncated body.
                    if let Some(ref mut sd) = streaming_decoder {
                        let decoded = sd.feed(data)?;
                        if let Some(s) = scanner_sink.as_deref_mut() {
                            if !decoded.is_empty() {
                                s(&decoded);
                            }
                        }
                    } else if let Some(s) = scanner_sink.as_deref_mut() {
                        s(data);
                    }
                    body.extend_from_slice(data);
                    self.account_recv(stream_id, data.len());
                    if frame.header.flags & flags::DATA_END_STREAM != 0 {
                        stream_done = true;
                    }
                }
                FramePayload::RstStream { error_code } => {
                    return Err(NetError::MalformedHttp(format!(
                        "h2 stream {stream_id} reset: {error_code:?}"
                    )));
                }
                FramePayload::PushPromise { .. } => {
                    // ENABLE_PUSH=0; a compliant server never sends this.
                }
                _ => {}
            }
        }

        // Finish streaming decoder to flush any remaining decoded bytes.
        if let Some(ref mut sd) = streaming_decoder {
            let decoded = sd.finish()?;
            if let Some(s) = scanner_sink.as_deref_mut() {
                if !decoded.is_empty() {
                    s(&decoded);
                }
            }
        }

        if !got_headers {
            return Err(NetError::MalformedHttp(
                "h2 response ended without HEADERS".into(),
            ));
        }
        self.last_headers_at = headers_at;
        Ok(Response {
            status,
            reason,
            http_minor: 2,
            headers,
            body,
            keep_alive: true,
        })
    }

    // ---- KYVELIX-W181A: interim (1xx) responses — Early Hints --------------

    /// Record one interim response the peer sent on `stream_id`.
    ///
    /// Capped per stream and per connection: a compliant server sends a
    /// handful of 103s, and the caps keep a long-lived connection (or a peer
    /// that streams interim heads forever) from growing unbounded state.
    fn record_early_hint(&mut self, stream_id: u32, hint: EarlyHint) {
        let per_stream = self
            .early_hints
            .iter()
            .filter(|(sid, _)| *sid == stream_id)
            .count();
        if per_stream >= MAX_EARLY_HINTS_PER_STREAM
            || self.early_hints.len() >= MAX_EARLY_HINTS_PER_CONN
        {
            return;
        }
        self.early_hints.push((stream_id, hint));
    }

    /// Interim (1xx) responses the peer sent on `stream_id`, in arrival order —
    /// 103 Early Hints (RFC 8297) and friends. Empty when the server sent none.
    pub fn early_hints(&self, stream_id: u32) -> impl Iterator<Item = &EarlyHint> + '_ {
        self.early_hints
            .iter()
            .filter(move |(sid, _)| *sid == stream_id)
            .map(|(_, hint)| hint)
    }

    /// Drain the interim responses recorded for `stream_id`, in arrival order.
    ///
    /// This is the CDP hook: `Network.responseReceivedEarlyHints` is emitted
    /// from what this returns, after the final response has been assembled.
    /// Hints recorded for other streams are left in place.
    pub fn take_early_hints(&mut self, stream_id: u32) -> Vec<EarlyHint> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.early_hints.len() {
            if self.early_hints[i].0 == stream_id {
                out.push(self.early_hints.remove(i).1);
            } else {
                i += 1;
            }
        }
        out
    }

    /// Drain every interim response recorded on this connection, all streams,
    /// in arrival order. For a single-request driver the stream id is implicit.
    pub fn take_all_early_hints(&mut self) -> Vec<EarlyHint> {
        std::mem::take(&mut self.early_hints)
            .into_iter()
            .map(|(_, hint)| hint)
            .collect()
    }

    /// Fold one decoded response head into the in-progress response.
    /// Pseudo-headers other than `:status` are dropped (the h1 `Response` has
    /// no field for them).
    ///
    /// Returns `true` when the head is the FINAL response head. A 1xx head is
    /// an interim response (RFC 9110 §15.2): it is recorded as an early hint
    /// (RFC 8297) and `false` comes back, so the reader keeps going until the
    /// final head — and the interim fields never reach the `Response`.
    ///
    /// The interim branch writes nothing to the response accumulators, so an
    /// interim head can neither become the answer nor leak a field into it. A
    /// peer that sends an interim head AFTER the final one (illegal — RFC 9110
    /// §15.2 requires interim responses to precede the final one) is therefore
    /// harmless: the assembled response is left exactly as it was.
    fn absorb_response_head(
        &mut self,
        stream_id: u32,
        decoded: &[(String, String)],
        status: &mut u16,
        reason: &mut String,
        headers: &mut Headers,
    ) -> bool {
        let head_status = decoded
            .iter()
            .find(|(name, _)| name == ":status")
            .and_then(|(_, value)| value.parse::<u16>().ok())
            .unwrap_or(0);
        if is_interim(head_status) {
            let mut interim = Headers::new();
            for (name, value) in decoded {
                if !name.starts_with(':') {
                    interim.append(name.clone(), value.clone());
                }
            }
            self.record_early_hint(stream_id, EarlyHint::from_headers(head_status, interim));
            // Nothing is written to `status`/`reason`/`headers`: the reader
            // keeps going until the final head arrives.
            return false;
        }
        for (name, value) in decoded {
            if name == ":status" {
                *status = head_status;
            } else if !name.starts_with(':') {
                headers.append(name.clone(), value.clone());
            }
        }
        if reason.is_empty() {
            *reason = reason_phrase(*status).to_string();
        }
        true
    }

    /// Service one connection-level (stream 0) frame: apply + ACK the peer's
    /// SETTINGS, answer PINGs, track GOAWAY and connection WINDOW_UPDATEs.
    ///
    /// Shared by the preface pump and the response reader so both paths behave
    /// identically.
    fn service_connection_frame(&mut self, frame: &Frame) -> Result<ConnFrame, NetError> {
        match &frame.payload {
            FramePayload::Settings {
                ack: false,
                settings,
            } => {
                self.apply_server_settings(settings);
                self.send_settings_ack()?;
                self.server_settings_seen = true;
                Ok(ConnFrame::ServerSettings)
            }
            FramePayload::Settings { ack: true, .. } => Ok(ConnFrame::Other),
            FramePayload::Ping {
                ack: false,
                opaque_data,
            } => {
                let ack = Frame {
                    header: FrameHeader {
                        length: 0,
                        frame_type: FrameType::Ping,
                        flags: flags::PING_ACK,
                        stream_id: 0,
                    },
                    payload: FramePayload::Ping {
                        opaque_data: *opaque_data,
                        ack: true,
                    },
                };
                ack.write_to(&mut self.io)?;
                self.io.flush()?;
                Ok(ConnFrame::Other)
            }
            FramePayload::GoAway { .. } => {
                self.goaway = true;
                Ok(ConnFrame::GoAway)
            }
            FramePayload::WindowUpdate {
                window_size_increment,
            } => {
                let _ = self
                    .flow
                    .connection()
                    .receive_window_update(*window_size_increment);
                Ok(ConnFrame::Other)
            }
            _ => Ok(ConnFrame::Other),
        }
    }

    /// Apply the peer's SETTINGS to our send-side limits.
    fn apply_server_settings(&mut self, settings: &[Setting]) {
        for s in settings {
            match s.id {
                SettingId::MaxFrameSize => {
                    if (16384..=16_777_215).contains(&s.value) {
                        self.peer_max_frame_size = s.value;
                    }
                }
                SettingId::HeaderTableSize => {
                    // The peer's HEADER_TABLE_SIZE bounds the table OUR
                    // encoder may use when sending headers to it.
                    self.encoder.set_header_table_size(s.value as usize);
                }
                SettingId::MaxConcurrentStreams => {
                    // KYVELIX-W300A: the peer's stream cap bounds how many
                    // streams a batch may open at once.
                    self.peer_max_concurrent = Some(s.value);
                }
                _ => {}
            }
        }
    }

    fn send_settings_ack(&mut self) -> Result<(), NetError> {
        let ack = Frame {
            header: FrameHeader {
                length: 0,
                frame_type: FrameType::Settings,
                flags: flags::SETTINGS_ACK,
                stream_id: 0,
            },
            payload: FramePayload::Settings {
                settings: Vec::new(),
                ack: true,
            },
        };
        ack.write_to(&mut self.io)?;
        self.io.flush()?;
        Ok(())
    }

    /// Track receive windows and replenish with WINDOW_UPDATE when half consumed,
    /// so large responses never stall on flow control.
    ///
    /// KYVELIX-W747A: the stream-level window is tracked PER STREAM (see the
    /// `stream_recv` field). The connection-level window is unchanged.
    fn account_recv(&mut self, stream_id: u32, len: usize) {
        const CONN_TARGET: i64 = 15_728_640;
        self.conn_recv_window -= len as i64;
        if self.conn_recv_window <= CONN_TARGET / 2 {
            let inc = (CONN_TARGET - self.conn_recv_window) as u32;
            self.conn_recv_window = CONN_TARGET;
            let f = Frame {
                header: FrameHeader {
                    length: 4,
                    frame_type: FrameType::WindowUpdate,
                    flags: 0,
                    stream_id: 0,
                },
                payload: FramePayload::WindowUpdate {
                    window_size_increment: inc,
                },
            };
            let _ = f.write_to(&mut self.io);
        }
        let target = self.stream_target;
        // Find (or open) this stream's window entry.
        let idx = match self.stream_recv.iter().position(|(s, _)| *s == stream_id) {
            Some(i) => i,
            None => {
                // Bound the table: drop entries for streams that are no longer
                // in flight (a finished stream's entry is dead weight), then
                // the oldest entry if the table is still full. Dropping an
                // entry only re-opens that stream's window at `target` on its
                // next DATA frame, so the bound can never under-credit.
                if self.stream_recv.len() >= 64 {
                    let mut kept: Vec<(u32, i64)> = Vec::with_capacity(64);
                    for (s, w) in std::mem::take(&mut self.stream_recv) {
                        if s == stream_id || self.active_streams.contains(&s) {
                            kept.push((s, w));
                        }
                    }
                    self.stream_recv = kept;
                    if self.stream_recv.len() >= 64 {
                        self.stream_recv.remove(0);
                    }
                }
                self.stream_recv.push((stream_id, target));
                self.stream_recv.len() - 1
            }
        };
        self.stream_recv[idx].1 -= len as i64;
        if self.stream_recv[idx].1 <= target / 2 {
            let inc = (target - self.stream_recv[idx].1) as u32;
            self.stream_recv[idx].1 = target;
            let f = Frame {
                header: FrameHeader {
                    length: 4,
                    frame_type: FrameType::WindowUpdate,
                    flags: 0,
                    stream_id,
                },
                payload: FramePayload::WindowUpdate {
                    window_size_increment: inc,
                },
            };
            let _ = f.write_to(&mut self.io);
        }
        let _ = self.io.flush();
    }
}

/// Canonical reason phrase for the common statuses (h2 carries no phrase).
fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::sync::{Arc, Mutex};

    /// Build the request header list the driver would HPACK-encode, so we can
    /// assert pseudo-header order + priority header without a socket.
    fn request_headers(req: &Request, profile: &H2Profile) -> Vec<(String, String)> {
        let authority = urlh::host_header(&req.url).unwrap();
        let path = urlh::request_target(&req.url);
        let scheme = if urlh::is_secure(&req.url) {
            "https"
        } else {
            "http"
        };
        let mut headers = vec![
            (":method".to_string(), req.method.clone()),
            (":authority".to_string(), authority),
            (":scheme".to_string(), scheme.to_string()),
            (":path".to_string(), path),
        ];
        for (name, value) in req.headers.iter() {
            if name.starts_with(':') {
                continue;
            }
            let ln = name.to_ascii_lowercase();
            if matches!(
                ln.as_str(),
                "connection"
                    | "transfer-encoding"
                    | "keep-alive"
                    | "proxy-connection"
                    | "upgrade"
                    | "te"
                    | "host"
            ) {
                continue;
            }
            headers.push((name.to_string(), value.to_string()));
        }
        headers.push(("priority".to_string(), profile.priority_header.clone()));
        headers
    }

    #[test]
    fn request_pseudo_header_order_and_priority() {
        use url::Url;
        let profile = H2Profile::chrome_131_windows();
        let mut req =
            Request::get(Url::parse("https://127.0.0.1:9501/chrome-ref/h2-probe.html").unwrap());
        req.headers.append("user-agent", "HeadlessChrome/131");
        req.headers.append("accept", "text/html");
        let headers = request_headers(&req, &profile);
        // Chrome pseudo order: :method :authority :scheme :path.
        assert_eq!(headers[0].0, ":method");
        assert_eq!(headers[1].0, ":authority");
        assert_eq!(headers[2].0, ":scheme");
        assert_eq!(headers[3].0, ":path");
        assert_eq!(headers[1].1, "127.0.0.1:9501");
        // RFC 9218 priority header is appended last.
        assert_eq!(
            headers.last().unwrap(),
            &("priority".to_string(), "u=0, i".to_string())
        );
        // HPACK round-trips preserving order.
        let mut enc = Encoder::new();
        let block = enc.encode(&headers);
        let mut dec = Decoder::new();
        let decoded = dec.decode(&block).unwrap();
        assert_eq!(decoded, headers);
    }

    #[test]
    fn connection_specific_headers_stripped() {
        use url::Url;
        let profile = H2Profile::chrome_131_windows();
        let mut req = Request::get(Url::parse("https://example.com/").unwrap());
        req.headers.append("Connection", "keep-alive");
        req.headers.append("Host", "example.com");
        req.headers.append("Transfer-Encoding", "chunked");
        req.headers.append("accept", "*/*");
        let headers = request_headers(&req, &profile);
        let names: Vec<&str> = headers.iter().map(|(n, _)| n.as_str()).collect();
        assert!(!names.iter().any(|n| n.eq_ignore_ascii_case("connection")));
        assert!(!names.iter().any(|n| n.eq_ignore_ascii_case("host")));
        assert!(!names
            .iter()
            .any(|n| n.eq_ignore_ascii_case("transfer-encoding")));
        assert!(names.iter().any(|n| n.eq_ignore_ascii_case("accept")));
    }

    // ---- Preface pump: SETTINGS-ACK before the first HEADERS -----------------

    /// In-memory duplex: `read` serves a preloaded server-side byte stream (EOF
    /// once drained), `write` records everything the driver emits.
    #[derive(Default)]
    struct MockIo {
        from_server: VecDeque<u8>,
        to_server: Vec<u8>,
    }

    impl Read for MockIo {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.from_server.len().min(buf.len());
            for (i, b) in self.from_server.drain(..n).enumerate() {
                buf[i] = b;
            }
            Ok(n)
        }
    }

    impl std::io::Write for MockIo {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.to_server.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// `Io` handle sharing one [`MockIo`] with the test body, so the recorded
    /// bytes stay readable after the driver has consumed the transport.
    #[derive(Clone)]
    struct SharedMock(Arc<Mutex<MockIo>>);

    impl Read for SharedMock {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().read(buf)
        }
    }

    impl std::io::Write for SharedMock {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.lock().unwrap().flush()
        }
    }

    /// Frames the driver wrote, as `(type, flags, stream_id)`, in wire order
    /// (the 24-byte connection preface is skipped).
    fn written_frames(bytes: &[u8]) -> Vec<(FrameType, u8, u32)> {
        let mut out = Vec::new();
        let mut off = CONNECTION_PREFACE.len();
        while off + 9 <= bytes.len() {
            let len = u32::from_be_bytes([0, bytes[off], bytes[off + 1], bytes[off + 2]]) as usize;
            let ftype = FrameType::from_u8(bytes[off + 3]).expect("known frame type");
            let fl = bytes[off + 4];
            let sid = u32::from_be_bytes([
                bytes[off + 5],
                bytes[off + 6],
                bytes[off + 7],
                bytes[off + 8],
            ]) & 0x7fff_ffff;
            out.push((ftype, fl, sid));
            off += 9 + len;
        }
        out
    }

    /// The server's preface SETTINGS frame.
    fn server_settings_bytes() -> Vec<u8> {
        let frame = Frame {
            header: FrameHeader {
                length: 0,
                frame_type: FrameType::Settings,
                flags: 0,
                stream_id: 0,
            },
            payload: FramePayload::Settings {
                settings: vec![Setting {
                    id: SettingId::InitialWindowSize,
                    value: 65_535,
                }],
                ack: false,
            },
        };
        let mut out = Vec::new();
        frame.encode(&mut out);
        out
    }

    /// A complete 200 response on `stream_id` (HEADERS then DATA/END_STREAM).
    fn response_bytes(stream_id: u32, body: &[u8]) -> Vec<u8> {
        let mut enc = Encoder::new();
        let mut out = Vec::new();
        let block = enc.encode(&[(":status".to_string(), "200".to_string())]);
        let headers = Frame {
            header: FrameHeader {
                length: 0,
                frame_type: FrameType::Headers,
                flags: 0,
                stream_id,
            },
            payload: FramePayload::Headers {
                header_block: block,
                end_stream: false,
                end_headers: true,
                padded: false,
                priority: None,
            },
        };
        headers.encode(&mut out);
        let data = Frame {
            header: FrameHeader {
                length: 0,
                frame_type: FrameType::Data,
                flags: 0,
                stream_id,
            },
            payload: FramePayload::Data {
                data: body.to_vec(),
                padded: false,
                end_stream: true,
            },
        };
        data.encode(&mut out);
        out
    }

    /// KYVELIX-W387A wire order: the request HEADERS are written together
    /// with the client preface, and the server's coalesced SETTINGS is ACKed
    /// by the pump once the request is on the wire — no round trip is spent
    /// waiting for SETTINGS before HEADERS. The server here coalesces its
    /// SETTINGS, a PING and the whole response into one segment — the pump
    /// must ACK the SETTINGS before the response reader consumes frames and
    /// still deliver the response intact.
    ///
    /// Note the PING-ACK lands *after* the HEADERS: the pump stops at the
    /// server's SETTINGS (it cannot read further ahead without blocking, see
    /// [`H2Conn::await_server_settings`]), so a PING coalesced with the preface
    /// is answered by the response reader.
    #[test]
    fn preface_pump_acks_settings_after_request_without_waiting() {
        use url::Url;
        let mut from_server = server_settings_bytes();
        let ping = Frame {
            header: FrameHeader {
                length: 0,
                frame_type: FrameType::Ping,
                flags: 0,
                stream_id: 0,
            },
            payload: FramePayload::Ping {
                opaque_data: [1, 2, 3, 4, 5, 6, 7, 8],
                ack: false,
            },
        };
        ping.encode(&mut from_server);
        from_server.extend_from_slice(&response_bytes(1, b"KYVELIX-PUMP-OK"));

        let io = Arc::new(Mutex::new(MockIo {
            from_server: from_server.into(),
            to_server: Vec::new(),
        }));
        let mut conn = H2Conn::new(
            Box::new(SharedMock(Arc::clone(&io))),
            H2Profile::chrome_131_windows(),
        false,
        )
        .expect("conn builds");
        let req = Request::get(Url::parse("https://example.com/").unwrap());
        let resp = conn.roundtrip(&req).expect("roundtrip completes");

        // The coalesced response frames survived the pump.
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"KYVELIX-PUMP-OK");

        let frames = written_frames(&io.lock().unwrap().to_server);
        let ack_at = frames
            .iter()
            .position(|(t, f, _)| *t == FrameType::Settings && *f == flags::SETTINGS_ACK)
            .expect("SETTINGS-ACK written");
        let headers_at = frames
            .iter()
            .position(|(t, _, _)| *t == FrameType::Headers)
            .expect("HEADERS written");
        assert!(
            headers_at < ack_at,
            "the first HEADERS (index {headers_at}) must be written before the SETTINGS-ACK (index {ack_at}) — the request does not wait an RTT for server SETTINGS: {frames:?}"
        );
        assert_eq!(
            frames,
            vec![
                (FrameType::Settings, 0, 0),
                (FrameType::WindowUpdate, 0, 0),
                // KYVELIX-W387A: the request rides the same flight as the
                // preface; no RTT is spent waiting for server SETTINGS.
                (
                    FrameType::Headers,
                    flags::HEADERS_END_STREAM
                        | flags::HEADERS_END_HEADERS
                        | flags::HEADERS_PRIORITY,
                    1
                ),
                (FrameType::Settings, flags::SETTINGS_ACK, 0),
                (FrameType::Ping, flags::PING_ACK, 0),
            ],
            "HEADERS precede the SETTINGS-ACK; the coalesced PING is answered by the response reader"
        );
    }

    /// A peer that answers before its SETTINGS (illegal, but must not break the
    /// request): the pump stashes the response frames, gives up at EOF, and the
    /// request still completes through the lazy-ACK path.
    #[test]
    fn preface_pump_falls_back_when_server_never_sends_settings() {
        use url::Url;
        let io = Arc::new(Mutex::new(MockIo {
            from_server: response_bytes(1, b"NO-SETTINGS").into(),
            to_server: Vec::new(),
        }));
        let mut conn = H2Conn::new(
            Box::new(SharedMock(Arc::clone(&io))),
            H2Profile::chrome_131_windows(),
        false,
        )
        .expect("conn builds");
        let req = Request::get(Url::parse("https://example.com/").unwrap());
        let resp = conn.roundtrip(&req).expect("roundtrip completes");

        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"NO-SETTINGS");

        let frames = written_frames(&io.lock().unwrap().to_server);
        assert_eq!(
            frames,
            vec![
                (FrameType::Settings, 0, 0),
                (FrameType::WindowUpdate, 0, 0),
                (
                    FrameType::Headers,
                    flags::HEADERS_END_STREAM
                        | flags::HEADERS_END_HEADERS
                        | flags::HEADERS_PRIORITY,
                    1
                ),
            ],
            "no SETTINGS arrived, so nothing is ACKed before the HEADERS"
        );
    }

    // ---- KYVELIX-W181A: interim (1xx) responses — Early Hints -------------

    /// One HEADERS frame carrying `headers` on `stream_id`, END_HEADERS set,
    /// END_STREAM clear (an interim head never ends the stream).
    fn headers_frame_bytes(stream_id: u32, headers: &[(String, String)]) -> Vec<u8> {
        let mut enc = Encoder::new();
        let block = enc.encode(headers);
        let frame = Frame {
            header: FrameHeader {
                length: 0,
                frame_type: FrameType::Headers,
                flags: flags::HEADERS_END_HEADERS,
                stream_id,
            },
            payload: FramePayload::Headers {
                header_block: block,
                end_stream: false,
                end_headers: true,
                padded: false,
                priority: None,
            },
        };
        let mut out = Vec::new();
        frame.encode(&mut out);
        out
    }

    /// A HEADERS frame WITHOUT END_HEADERS, so the head arrives as
    /// HEADERS + CONTINUATION (the split path in `read_response`).
    fn split_headers_bytes(stream_id: u32, headers: &[(String, String)]) -> Vec<u8> {
        let mut enc = Encoder::new();
        let block = enc.encode(headers);
        let first = Frame {
            header: FrameHeader {
                length: 0,
                frame_type: FrameType::Headers,
                flags: 0,
                stream_id,
            },
            payload: FramePayload::Headers {
                header_block: block.clone(),
                end_stream: false,
                end_headers: false,
                padded: false,
                priority: None,
            },
        };
        let mut out = Vec::new();
        first.encode(&mut out);
        let cont = Frame {
            header: FrameHeader {
                length: 0,
                frame_type: FrameType::Continuation,
                flags: flags::HEADERS_END_HEADERS,
                stream_id,
            },
            payload: FramePayload::Continuation {
                header_block: Vec::new(),
                end_headers: true,
            },
        };
        cont.encode(&mut out);
        out
    }

    /// The DATA frame that closes `stream_id` with `body`.
    fn data_end_bytes(stream_id: u32, body: &[u8]) -> Vec<u8> {
        let frame = Frame {
            header: FrameHeader {
                length: 0,
                frame_type: FrameType::Data,
                flags: flags::DATA_END_STREAM,
                stream_id,
            },
            payload: FramePayload::Data {
                data: body.to_vec(),
                padded: false,
                end_stream: true,
            },
        };
        let mut out = Vec::new();
        frame.encode(&mut out);
        out
    }

    #[test]
    fn h2_interim_103_early_hints_collected() {
        use url::Url;
        let mut from_server = server_settings_bytes();
        from_server.extend_from_slice(&headers_frame_bytes(
            1,
            &[
                (":status".to_string(), "103".to_string()),
                (
                    "link".to_string(),
                    "</s.css>; rel=preload; as=style".to_string(),
                ),
            ],
        ));
        from_server.extend_from_slice(&response_bytes(1, b"FINAL"));

        let io = Arc::new(Mutex::new(MockIo {
            from_server: from_server.into(),
            to_server: Vec::new(),
        }));
        let mut conn = H2Conn::new(
            Box::new(SharedMock(Arc::clone(&io))),
            H2Profile::chrome_131_windows(),
        false,
        )
        .expect("conn builds");
        let req = Request::get(Url::parse("https://example.com/").unwrap());
        let resp = conn.roundtrip(&req).expect("roundtrip completes");

        // The final response is intact — the 103 is not the answer.
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"FINAL");
        // ... and the interim headers never leak into it.
        assert_eq!(resp.headers.get("link"), None);

        let hints = conn.take_early_hints(1);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].status, 103);
        assert_eq!(hints[0].links.len(), 1);
        assert_eq!(hints[0].links[0].target, "/s.css");
        assert!(hints[0].links[0].is_preload());
        assert_eq!(hints[0].links[0].as_dest.as_deref(), Some("style"));
        // Drained: a second take is empty, and the accessor agrees.
        assert!(conn.take_early_hints(1).is_empty());
        assert_eq!(conn.early_hints(1).count(), 0);
    }

    #[test]
    fn h2_multiple_interim_heads_collected_in_order() {
        use url::Url;
        let mut from_server = server_settings_bytes();
        from_server.extend_from_slice(&headers_frame_bytes(
            1,
            &[(":status".to_string(), "100".to_string())],
        ));
        from_server.extend_from_slice(&headers_frame_bytes(
            1,
            &[
                (":status".to_string(), "103".to_string()),
                (
                    "link".to_string(),
                    "</a.css>; rel=preload; as=style".to_string(),
                ),
            ],
        ));
        from_server.extend_from_slice(&headers_frame_bytes(
            1,
            &[
                (":status".to_string(), "103".to_string()),
                (
                    "link".to_string(),
                    "</b.js>; rel=preload; as=script, </c>; rel=preconnect".to_string(),
                ),
            ],
        ));
        from_server.extend_from_slice(&response_bytes(1, b"OK"));

        let io = Arc::new(Mutex::new(MockIo {
            from_server: from_server.into(),
            to_server: Vec::new(),
        }));
        let mut conn = H2Conn::new(
            Box::new(SharedMock(Arc::clone(&io))),
            H2Profile::chrome_131_windows(),
        false,
        )
        .expect("conn builds");
        let req = Request::get(Url::parse("https://example.com/").unwrap());
        let resp = conn.roundtrip(&req).expect("roundtrip completes");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"OK");

        let hints = conn.take_early_hints(1);
        assert_eq!(hints.len(), 3);
        assert_eq!(hints[0].status, 100);
        assert!(hints[0].links.is_empty());
        assert_eq!(hints[1].status, 103);
        assert_eq!(hints[1].links[0].target, "/a.css");
        assert_eq!(hints[2].status, 103);
        assert_eq!(hints[2].links.len(), 2);
        assert_eq!(hints[2].links[0].target, "/b.js");
        assert!(hints[2].links[1].is_preconnect());
    }

    #[test]
    fn h2_interim_103_then_redirect() {
        use url::Url;
        let mut from_server = server_settings_bytes();
        from_server.extend_from_slice(&headers_frame_bytes(
            1,
            &[
                (":status".to_string(), "103".to_string()),
                (
                    "link".to_string(),
                    "</next.css>; rel=preload; as=style".to_string(),
                ),
            ],
        ));
        from_server.extend_from_slice(&headers_frame_bytes(
            1,
            &[
                (":status".to_string(), "301".to_string()),
                ("location".to_string(), "/next".to_string()),
            ],
        ));
        from_server.extend_from_slice(&data_end_bytes(1, b""));

        let io = Arc::new(Mutex::new(MockIo {
            from_server: from_server.into(),
            to_server: Vec::new(),
        }));
        let mut conn = H2Conn::new(
            Box::new(SharedMock(Arc::clone(&io))),
            H2Profile::chrome_131_windows(),
        false,
        )
        .expect("conn builds");
        let req = Request::get(Url::parse("https://example.com/").unwrap());
        let resp = conn.roundtrip(&req).expect("roundtrip completes");

        // Early Hints on a redirect: the redirect is the final response, and
        // the hints still belong to the hop that carried them.
        assert_eq!(resp.status, 301);
        assert!(resp.is_redirect());
        assert_eq!(resp.headers.get("location"), Some("/next"));
        assert_eq!(resp.headers.get("link"), None);
        let hints = conn.take_early_hints(1);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].links[0].target, "/next.css");
    }

    #[test]
    fn h2_interim_headers_not_leaked_into_final() {
        use url::Url;
        let mut from_server = server_settings_bytes();
        from_server.extend_from_slice(&headers_frame_bytes(
            1,
            &[
                (":status".to_string(), "103".to_string()),
                ("x-interim".to_string(), "1".to_string()),
                ("link".to_string(), "</a>; rel=preload".to_string()),
            ],
        ));
        from_server.extend_from_slice(&headers_frame_bytes(
            1,
            &[
                (":status".to_string(), "200".to_string()),
                ("x-final".to_string(), "2".to_string()),
            ],
        ));
        from_server.extend_from_slice(&data_end_bytes(1, b""));

        let io = Arc::new(Mutex::new(MockIo {
            from_server: from_server.into(),
            to_server: Vec::new(),
        }));
        let mut conn = H2Conn::new(
            Box::new(SharedMock(Arc::clone(&io))),
            H2Profile::chrome_131_windows(),
        false,
        )
        .expect("conn builds");
        let req = Request::get(Url::parse("https://example.com/").unwrap());
        let resp = conn.roundtrip(&req).expect("roundtrip completes");

        assert_eq!(resp.status, 200);
        assert_eq!(resp.headers.get("x-final"), Some("2"));
        // The interim fields are gone from the final head...
        assert_eq!(resp.headers.get("x-interim"), None);
        assert_eq!(resp.headers.get("link"), None);
        // ... and preserved on the recorded hint.
        let hints = conn.take_early_hints(1);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].headers.get("x-interim"), Some("1"));
        // The h2 pseudo-headers are dropped from the interim record.
        assert_eq!(hints[0].headers.get(":status"), None);
    }

    #[test]
    fn h2_interim_head_split_across_continuation() {
        use url::Url;
        let mut from_server = server_settings_bytes();
        from_server.extend_from_slice(&split_headers_bytes(
            1,
            &[
                (":status".to_string(), "103".to_string()),
                (
                    "link".to_string(),
                    "</split.css>; rel=preload; as=style".to_string(),
                ),
            ],
        ));
        from_server.extend_from_slice(&response_bytes(1, b"SPLIT-OK"));

        let io = Arc::new(Mutex::new(MockIo {
            from_server: from_server.into(),
            to_server: Vec::new(),
        }));
        let mut conn = H2Conn::new(
            Box::new(SharedMock(Arc::clone(&io))),
            H2Profile::chrome_131_windows(),
        false,
        )
        .expect("conn builds");
        let req = Request::get(Url::parse("https://example.com/").unwrap());
        let resp = conn.roundtrip(&req).expect("roundtrip completes");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"SPLIT-OK");
        let hints = conn.take_early_hints(1);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].links[0].target, "/split.css");
    }

    #[test]
    fn h2_no_interim_means_no_hints() {
        use url::Url;
        let mut from_server = server_settings_bytes();
        from_server.extend_from_slice(&response_bytes(1, b"PLAIN"));
        let io = Arc::new(Mutex::new(MockIo {
            from_server: from_server.into(),
            to_server: Vec::new(),
        }));
        let mut conn = H2Conn::new(
            Box::new(SharedMock(Arc::clone(&io))),
            H2Profile::chrome_131_windows(),
        false,
        )
        .expect("conn builds");
        let req = Request::get(Url::parse("https://example.com/").unwrap());
        let resp = conn.roundtrip(&req).expect("roundtrip completes");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"PLAIN");
        assert!(conn.early_hints(1).next().is_none());
        assert!(conn.take_early_hints(1).is_empty());
        assert!(conn.take_all_early_hints().is_empty());
    }

    /// A peer that sends an interim head AFTER the final one (illegal — RFC
    /// 9110 §15.2 requires interim responses to precede the final one) must not
    /// damage the assembled response: the 103 is recorded as a hint and the
    /// final head is left exactly as it was.
    #[test]
    fn h2_interim_after_final_is_harmless() {
        use url::Url;
        let mut from_server = server_settings_bytes();
        from_server.extend_from_slice(&headers_frame_bytes(
            1,
            &[
                (":status".to_string(), "200".to_string()),
                ("content-type".to_string(), "text/plain".to_string()),
            ],
        ));
        from_server.extend_from_slice(&headers_frame_bytes(
            1,
            &[
                (":status".to_string(), "103".to_string()),
                ("link".to_string(), "</late.css>; rel=preload".to_string()),
            ],
        ));
        from_server.extend_from_slice(&data_end_bytes(1, b"LATE"));

        let io = Arc::new(Mutex::new(MockIo {
            from_server: from_server.into(),
            to_server: Vec::new(),
        }));
        let mut conn = H2Conn::new(
            Box::new(SharedMock(Arc::clone(&io))),
            H2Profile::chrome_131_windows(),
        false,
        )
        .expect("conn builds");
        let req = Request::get(Url::parse("https://example.com/").unwrap());
        let resp = conn.roundtrip(&req).expect("roundtrip completes");

        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"LATE");
        assert_eq!(resp.headers.get("content-type"), Some("text/plain"));
        assert_eq!(resp.headers.get("link"), None);
        let hints = conn.take_early_hints(1);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].links[0].target, "/late.css");
    }

    #[test]
    fn h2_interim_stream_scoped_accessors() {
        use url::Url;
        let mut from_server = server_settings_bytes();
        from_server.extend_from_slice(&headers_frame_bytes(
            1,
            &[
                (":status".to_string(), "103".to_string()),
                ("link".to_string(), "</one.css>; rel=preload".to_string()),
            ],
        ));
        from_server.extend_from_slice(&response_bytes(1, b"ONE"));

        let io = Arc::new(Mutex::new(MockIo {
            from_server: from_server.into(),
            to_server: Vec::new(),
        }));
        let mut conn = H2Conn::new(
            Box::new(SharedMock(Arc::clone(&io))),
            H2Profile::chrome_131_windows(),
        false,
        )
        .expect("conn builds");
        let req = Request::get(Url::parse("https://example.com/").unwrap());
        let _ = conn.roundtrip(&req).expect("roundtrip completes");

        // Stream 1's hints are visible; another stream's are not.
        assert_eq!(conn.early_hints(1).count(), 1);
        assert_eq!(conn.early_hints(3).count(), 0);
        // Draining one stream leaves the others alone.
        assert!(conn.take_early_hints(3).is_empty());
        assert_eq!(conn.take_early_hints(1).len(), 1);
        assert_eq!(conn.take_all_early_hints().len(), 0);
    }

    #[test]
    fn w502a_stash_frame_grows_instead_of_dropping() {
        let io = Arc::new(Mutex::new(MockIo::default()));
        let mut conn = H2Conn::new(
            Box::new(SharedMock(Arc::clone(&io))),
            H2Profile::chrome_131_windows(),
            false,
        )
        .expect("conn builds");
        conn.stash_capacity = 1;
        for i in 0..3u8 {
            let frame = Frame {
                header: FrameHeader {
                    length: 0,
                    frame_type: FrameType::Ping,
                    flags: 0,
                    stream_id: 0,
                },
                payload: FramePayload::Ping {
                    opaque_data: [i; 8],
                    ack: false,
                },
            };
            conn.stash_frame(frame).expect("stash grows, never drops");
        }
        assert_eq!(conn.pending.len(), 3);
        assert!(conn.stash_capacity >= 3);
    }

    #[test]
    fn w502a_streaming_decode_error_propagates() {
        use url::Url;
        let mut from_server = server_settings_bytes();
        let mut enc = Encoder::new();
        let block = enc.encode(&[
            (":status".to_string(), "200".to_string()),
            ("content-type".to_string(), "text/html".to_string()),
            ("content-encoding".to_string(), "gzip".to_string()),
        ]);
        let headers = Frame {
            header: FrameHeader {
                length: 0,
                frame_type: FrameType::Headers,
                flags: 0,
                stream_id: 1,
            },
            payload: FramePayload::Headers {
                header_block: block,
                end_stream: false,
                end_headers: true,
                padded: false,
                priority: None,
            },
        };
        headers.encode(&mut from_server);
        let data = Frame {
            header: FrameHeader {
                length: 0,
                frame_type: FrameType::Data,
                flags: 0,
                stream_id: 1,
            },
            payload: FramePayload::Data {
                data: b"not a gzip stream".to_vec(),
                padded: false,
                end_stream: true,
            },
        };
        data.encode(&mut from_server);
        let io = Arc::new(Mutex::new(MockIo {
            from_server: from_server.into(),
            to_server: Vec::new(),
        }));
        let mut conn = H2Conn::new(
            Box::new(SharedMock(Arc::clone(&io))),
            H2Profile::chrome_131_windows(),
            false,
        )
        .expect("conn builds");
        let req = Request::get(Url::parse("https://example.com/").unwrap());
        let mut sink = |_: &[u8]| {};
        let res = conn.roundtrip_with_sink(&req, &mut sink);
        assert!(
            matches!(res, Err(NetError::ContentDecoding(_))),
            "expected ContentDecoding error, got {res:?}"
        );
    }

    /// KYVELIX-W747A: the stream-level receive window is tracked PER STREAM.
    /// Consuming on one stream must never replenish another, and a stream that
    /// has consumed little must keep its window (the pre-W747A shared counter
    /// credited every replenishment to whichever stream was being read).
    #[test]
    fn w747a_stream_receive_windows_are_per_stream() {
        let io = Arc::new(Mutex::new(MockIo {
            from_server: VecDeque::new(),
            to_server: Vec::new(),
        }));
        // `preface_sent = true`: nothing is written up front, so every frame
        // recorded below was caused by this test's `account_recv` calls.
        let mut conn = H2Conn::new(
            Box::new(SharedMock(Arc::clone(&io))),
            H2Profile::chrome_131_windows(),
            true,
        )
        .expect("conn builds");
        // Every WINDOW_UPDATE written so far, as (stream_id, increment).
        fn window_updates(io: &Arc<Mutex<MockIo>>) -> Vec<(u32, u32)> {
            let g = io.lock().unwrap();
            let bytes = &g.to_server;
            let mut out = Vec::new();
            let mut off = 0usize;
            while off + 9 <= bytes.len() {
                let len =
                    u32::from_be_bytes([0, bytes[off], bytes[off + 1], bytes[off + 2]]) as usize;
                let is_window_update = bytes[off + 3] == 0x8;
                let sid = u32::from_be_bytes([
                    bytes[off + 5],
                    bytes[off + 6],
                    bytes[off + 7],
                    bytes[off + 8],
                ]) & 0x7fff_ffff;
                if is_window_update && off + 13 <= bytes.len() {
                    let inc = u32::from_be_bytes([
                        bytes[off + 9],
                        bytes[off + 10],
                        bytes[off + 11],
                        bytes[off + 12],
                    ]) & 0x7fff_ffff;
                    out.push((sid, inc));
                }
                off += 9 + len;
            }
            out
        }
        // 1 MiB on stream 1 then 2.5 MiB on stream 3: both stay above half of
        // the 6 MiB advertised window, so NEITHER may be replenished. (The old
        // shared counter was at 2.79 MiB here and sent a WINDOW_UPDATE for
        // stream 3 for bytes stream 1 had consumed.)
        conn.account_recv(1, 1_000_000);
        conn.account_recv(3, 2_500_000);
        assert!(
            window_updates(&io).is_empty(),
            "no stream is half-consumed yet, got {:?}",
            window_updates(&io)
        );
        // Stream 1 now crosses half of ITS window: exactly one update, on
        // stream 1, restoring it to the advertised 6 MiB.
        conn.account_recv(1, 3_000_000);
        assert_eq!(
            window_updates(&io),
            vec![(1, 4_000_000)],
            "only stream 1 is replenished, and only for its own consumption"
        );
        // Stream 3 has consumed 2.5 MiB of its own 6 MiB — still untouched.
        conn.account_recv(3, 1_000);
        assert_eq!(
            window_updates(&io),
            vec![(1, 4_000_000)],
            "stream 3 keeps its window until it crosses half itself"
        );
    }
}
