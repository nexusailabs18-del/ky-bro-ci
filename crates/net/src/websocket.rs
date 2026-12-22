//! WebSocket client (RFC 6455 / HyBi-13) with permessage-deflate (RFC 7692).
//!
//! Implements framing, masking, fragmentation, ping/pong, close codes,
//! `Sec-WebSocket-Extensions` negotiation and CDP event emission.
//!
//! RFC 6455 conformance notes (audited wave 128A):
//! * §5.1 — client frames are always masked; masked server frames are rejected.
//! * §5.2 — minimal payload-length encoding is enforced, the 64-bit length's
//!   most significant bit must be 0, RSV2/RSV3 are rejected without a
//!   negotiated extension, reserved opcodes are rejected.
//! * §5.4 — a new data frame during a fragmented message is a protocol error;
//!   control frames may be interleaved between fragments.
//! * §5.5 — close payload is empty or >= 2 bytes, codes 1004/1005/1006/1015 and
//!   1016..=2999 are rejected on the wire, the reason must be valid UTF-8, and
//!   the close is echoed once (close handshake).
//! * §5.6 — text messages are validated as UTF-8 (failure => 1007).
//! * §4.2.2 — `Sec-WebSocket-Accept` is verified against the key we sent.
//! * RFC 7692 — permessage-deflate negotiation, RSV1 framing, context
//!   takeover / `no_context_takeover` and window-bits handling.

use std::io::{Read, Write};

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

use crate::error::NetError;
use crate::headers::Headers;
use url::Url;

/// Default maximum size of a single incoming frame payload (16 MiB).
pub const DEFAULT_MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;
/// Default maximum size of a reassembled message (64 MiB).
pub const DEFAULT_MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;
/// Chrome-compatible permessage-deflate offer (RFC 7692 §5.1).
pub const PERMESSAGE_DEFLATE_OFFER: &str = "permessage-deflate; client_max_window_bits";
/// Trailing empty stored DEFLATE block (`00 00 ff ff`) that terminates a
/// compressed message (RFC 7692 §7.2.1). A `Sync` flush emits it, so it is
/// never appended by hand — see [`PermessageDeflate::compress_message`].
const DEFLATE_EMPTY_BLOCK: [u8; 4] = [0x00, 0x00, 0xFF, 0xFF];

/// Masking-key / nonce material.
///
/// RFC 6455 §5.3 requires the masking key to be unpredictable; a bare
/// xorshift seeded from the clock is a detectable fingerprint (and trivially
/// predictable), so keys are derived from SHA-256 of the nanosecond clock
/// plus a monotonic counter. `sha2` is already a dependency of this crate.
fn rand_u32() -> u32 {
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e3779b97f4a7c15);
    let mut input = [0u8; 16];
    input[..8].copy_from_slice(&nanos.to_le_bytes());
    input[8..].copy_from_slice(&n.to_le_bytes());
    let digest = Sha256::digest(input);
    u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]])
}

fn rand_bytes_16() -> [u8; 16] {
    let mut b = [0u8; 16];
    for chunk in b.chunks_mut(4) {
        chunk.copy_from_slice(&rand_u32().to_be_bytes());
    }
    b
}

/// WebSocket opcodes (RFC 6455 §5.2).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsOpcode {
    Continuation = 0x0,
    Text = 0x1,
    Binary = 0x2,
    Close = 0x8,
    Ping = 0x9,
    Pong = 0xA,
}

impl WsOpcode {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x0 => Some(Self::Continuation),
            0x1 => Some(Self::Text),
            0x2 => Some(Self::Binary),
            0x8 => Some(Self::Close),
            0x9 => Some(Self::Ping),
            0xA => Some(Self::Pong),
            _ => None,
        }
    }

    pub fn is_control(&self) -> bool {
        *self as u8 >= 0x8
    }

    /// Data opcodes (0x0..=0x2) start or continue a message; control opcodes
    /// (0x8..=0xA) never do.
    pub fn is_data(&self) -> bool {
        !self.is_control()
    }
}

/// WebSocket close codes (RFC 6455 §7.4 + IANA registry).
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseCode {
    Normal = 1000,
    GoingAway = 1001,
    ProtocolError = 1002,
    UnsupportedData = 1003,
    Reserved1004 = 1004,
    NoStatus = 1005,
    AbnormalClosure = 1006,
    InvalidPayload = 1007,
    PolicyViolation = 1008,
    MessageTooBig = 1009,
    MandatoryExtension = 1010,
    InternalError = 1011,
    ServiceRestart = 1012,
    TryAgainLater = 1013,
    BadGateway = 1014,
    TlsHandshake = 1015,
}

impl CloseCode {
    /// Map a wire code to the enum. Codes outside 1000..=1015 (including the
    /// valid 3000..=4999 range) collapse to `ProtocolError`; use
    /// [`WsClient::close_code_raw`] to recover the exact value.
    pub fn from_u16(v: u16) -> Self {
        match v {
            1000 => Self::Normal,
            1001 => Self::GoingAway,
            1002 => Self::ProtocolError,
            1003 => Self::UnsupportedData,
            1004 => Self::Reserved1004,
            1005 => Self::NoStatus,
            1006 => Self::AbnormalClosure,
            1007 => Self::InvalidPayload,
            1008 => Self::PolicyViolation,
            1009 => Self::MessageTooBig,
            1010 => Self::MandatoryExtension,
            1011 => Self::InternalError,
            1012 => Self::ServiceRestart,
            1013 => Self::TryAgainLater,
            1014 => Self::BadGateway,
            1015 => Self::TlsHandshake,
            _ => Self::ProtocolError,
        }
    }
}

/// Validate a close code observed on the wire (RFC 6455 §5.5.1 / §7.4.1).
fn validate_received_close_code(code: u16) -> Result<(), NetError> {
    match code {
        1000..=1003 | 1007..=1014 | 3000..=4999 => Ok(()),
        1004 | 1005 | 1006 | 1015 => Err(NetError::MalformedHttp(format!(
            "close code {code} must not be sent on the wire"
        ))),
        1016..=2999 => Err(NetError::MalformedHttp(format!(
            "close code {code} is reserved"
        ))),
        _ => Err(NetError::MalformedHttp(format!(
            "invalid close code {code}"
        ))),
    }
}

/// A WebSocket frame.
#[derive(Debug, Clone)]
pub struct WsFrame {
    pub fin: bool,
    pub rsv1: bool,
    pub rsv2: bool,
    pub rsv3: bool,
    pub opcode: WsOpcode,
    pub masked: bool,
    pub masking_key: [u8; 4],
    pub payload: Vec<u8>,
}

impl WsFrame {
    /// Build a data frame with explicit FIN/RSV1 (fragments, compressed
    /// messages). `masked` only records the intent — the payload stays in
    /// clear in memory and the mask is applied at encode time.
    pub fn new_data_frame(
        opcode: WsOpcode,
        fin: bool,
        rsv1: bool,
        payload: Vec<u8>,
        masked: bool,
    ) -> Self {
        let mut frame = Self {
            fin,
            rsv1,
            rsv2: false,
            rsv3: false,
            opcode,
            masked,
            masking_key: [0; 4],
            payload,
        };
        if masked {
            frame.masking_key = rand_u32().to_be_bytes();
        }
        frame
    }

    pub fn new_text(payload: String, masked: bool) -> Self {
        Self::new_data_frame(WsOpcode::Text, true, false, payload.into_bytes(), masked)
    }

    pub fn new_binary(payload: Vec<u8>, masked: bool) -> Self {
        Self::new_data_frame(WsOpcode::Binary, true, false, payload, masked)
    }

    pub fn new_ping(payload: Vec<u8>, masked: bool) -> Self {
        Self::new_data_frame(WsOpcode::Ping, true, false, payload, masked)
    }

    pub fn new_pong(payload: Vec<u8>, masked: bool) -> Self {
        Self::new_data_frame(WsOpcode::Pong, true, false, payload, masked)
    }

    pub fn new_close(code: CloseCode, reason: String, masked: bool) -> Self {
        let mut payload = Vec::with_capacity(2 + reason.len());
        payload.push((code as u16 >> 8) as u8);
        payload.push(code as u16 as u8);
        payload.extend_from_slice(reason.as_bytes());
        Self::new_data_frame(WsOpcode::Close, true, false, payload, masked)
    }

    /// Build a close frame from a raw (already validated) close payload.
    /// Used to echo a received close verbatim, including the empty form.
    pub fn new_close_raw(payload: Vec<u8>, masked: bool) -> Self {
        Self::new_data_frame(WsOpcode::Close, true, false, payload, masked)
    }

    fn apply_mask(&mut self) {
        for (i, byte) in self.payload.iter_mut().enumerate() {
            *byte ^= self.masking_key[i % 4];
        }
    }

    /// Encode frame to bytes.
    ///
    /// The payload is stored in the clear; masking is applied here, on the copy
    /// that goes on the wire, so `WsFrame::payload` always holds plaintext.
    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(2 + 4 + self.payload.len());

        // First byte: FIN + RSV + Opcode
        let mut b1 = self.opcode as u8;
        if self.fin {
            b1 |= 0x80;
        }
        if self.rsv1 {
            b1 |= 0x40;
        }
        if self.rsv2 {
            b1 |= 0x20;
        }
        if self.rsv3 {
            b1 |= 0x10;
        }
        buf.push(b1);

        // Second byte: MASK + Payload length (7 bits, then 16/64-bit forms)
        let len = self.payload.len();
        let mut b2 = if self.masked { 0x80 } else { 0 };
        if len < 126 {
            b2 |= len as u8;
            buf.push(b2);
        } else if len <= 65535 {
            b2 |= 126;
            buf.push(b2);
            buf.push((len >> 8) as u8);
            buf.push(len as u8);
        } else {
            b2 |= 127;
            buf.push(b2);
            for i in (0..8).rev() {
                buf.push((len >> (i * 8)) as u8);
            }
        }

        // Masking key
        if self.masked {
            buf.extend_from_slice(&self.masking_key);
        }

        // Payload (masked copy on the wire, plaintext in the struct)
        if self.masked {
            for (i, byte) in self.payload.iter().enumerate() {
                buf.push(byte ^ self.masking_key[i % 4]);
            }
        } else {
            buf.extend_from_slice(&self.payload);
        }

        buf
    }

    /// Decode frame from reader (default 16 MiB payload limit).
    pub fn decode<R: Read>(reader: &mut R) -> Result<Self, NetError> {
        Self::decode_with_limit(reader, DEFAULT_MAX_FRAME_SIZE)
    }

    /// Decode frame from reader, rejecting payloads larger than `max_payload`
    /// *before* allocating (RFC 6455 §5.2 hardening).
    pub fn decode_with_limit<R: Read>(
        reader: &mut R,
        max_payload: usize,
    ) -> Result<Self, NetError> {
        let mut header = [0u8; 2];
        reader.read_exact(&mut header)?;

        let fin = header[0] & 0x80 != 0;
        let rsv1 = header[0] & 0x40 != 0;
        let rsv2 = header[0] & 0x20 != 0;
        let rsv3 = header[0] & 0x10 != 0;
        let opcode = WsOpcode::from_u8(header[0] & 0x0F).ok_or_else(|| {
            NetError::MalformedHttp(format!("invalid opcode {}", header[0] & 0x0F))
        })?;

        let masked = header[1] & 0x80 != 0;
        let len7 = header[1] & 0x7F;
        let len: usize;

        match len7 {
            126 => {
                let mut ext = [0u8; 2];
                reader.read_exact(&mut ext)?;
                len = u16::from_be_bytes(ext) as usize;
                // RFC 6455 §5.2: the minimal number of bytes MUST be used.
                if len < 126 {
                    return Err(NetError::MalformedHttp(format!(
                        "non-minimal 16-bit payload length {len}"
                    )));
                }
            }
            127 => {
                let mut ext = [0u8; 8];
                reader.read_exact(&mut ext)?;
                // RFC 6455 §5.2: the most significant bit MUST be 0.
                if ext[0] & 0x80 != 0 {
                    return Err(NetError::MalformedHttp(
                        "64-bit payload length has the high bit set".into(),
                    ));
                }
                let v = u64::from_be_bytes(ext);
                if v < 65536 {
                    return Err(NetError::MalformedHttp(format!(
                        "non-minimal 64-bit payload length {v}"
                    )));
                }
                len = usize::try_from(v).map_err(|_| {
                    NetError::MalformedHttp(format!("payload length {v} too large"))
                })?;
            }
            n => len = n as usize,
        }

        // RFC 6455 §5.5: control frames are at most 125 bytes and unfragmented.
        if opcode.is_control() {
            if !fin {
                return Err(NetError::MalformedHttp("fragmented control frame".into()));
            }
            if len > 125 {
                return Err(NetError::MalformedHttp(format!(
                    "control frame payload too large ({len} > 125)"
                )));
            }
        }

        if len > max_payload {
            return Err(NetError::MalformedHttp(format!(
                "frame payload {len} exceeds max_frame_size {max_payload}"
            )));
        }

        let mut masking_key = [0u8; 4];
        if masked {
            reader.read_exact(&mut masking_key)?;
        }

        let mut payload = vec![0u8; len];
        if len > 0 {
            reader.read_exact(&mut payload)?;
        }

        let mut frame = Self {
            fin,
            rsv1,
            rsv2,
            rsv3,
            opcode,
            masked,
            masking_key,
            payload,
        };
        if masked {
            frame.apply_mask();
        }
        Ok(frame)
    }

    /// Write frame to writer.
    pub fn write_to<W: Write>(&self, writer: &mut W) -> Result<(), NetError> {
        writer.write_all(&self.encode())?;
        writer.flush()?;
        Ok(())
    }
}

/// Which side of the connection a [`PermessageDeflate`] codec serves.
/// The negotiated parameters are symmetric; only the role decides which
/// parameter governs the compressor versus the decompressor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeflateRole {
    /// We are the WebSocket client (`client_*` params govern our compressor).
    Client,
    /// We are the WebSocket server (`server_*` params govern our compressor).
    Server,
}

/// Negotiated permessage-deflate parameters (RFC 7692 §5.1).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PermessageDeflateParams {
    /// Peer's compressor resets its context after every message.
    pub server_no_context_takeover: bool,
    /// Our compressor resets its context after every message.
    pub client_no_context_takeover: bool,
    /// Peer's compressor window limit (base-2 log), if negotiated.
    pub server_max_window_bits: Option<u8>,
    /// Our compressor window limit (base-2 log), if negotiated.
    pub client_max_window_bits: Option<u8>,
}

/// Find the permessage-deflate offer inside a `Sec-WebSocket-Extensions`
/// header value. Handles multiple comma-separated extension offers,
/// `;`-separated parameters, `key=value` and bare `key` forms, and is
/// case-insensitive on names. Returns `None` when permessage-deflate is absent.
pub fn parse_permessage_deflate(header: &str) -> Option<PermessageDeflateParams> {
    for offer in header.split(',') {
        let mut parts = offer.split(';');
        let name = parts.next()?.trim();
        if !name.eq_ignore_ascii_case("permessage-deflate") {
            continue;
        }
        let mut params = PermessageDeflateParams::default();
        for part in parts {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let (key, value) = match part.split_once('=') {
                Some((k, v)) => (k.trim(), Some(v.trim())),
                None => (part, None),
            };
            match key.to_ascii_lowercase().as_str() {
                "server_no_context_takeover" => params.server_no_context_takeover = true,
                "client_no_context_takeover" => params.client_no_context_takeover = true,
                "server_max_window_bits" => {
                    params.server_max_window_bits = value.and_then(|v| v.parse().ok())
                }
                "client_max_window_bits" => {
                    params.client_max_window_bits = value.and_then(|v| v.parse().ok())
                }
                // Unknown parameters are ignored (lenient); see report.
                _ => {}
            }
        }
        return Some(params);
    }
    None
}

/// permessage-deflate message codec (RFC 7692 §7.2).
///
/// One instance per direction of one connection. Compression uses raw DEFLATE
/// (no zlib wrapper); each message is terminated by the `Sync` flush, which
/// byte-aligns the stream and emits the empty stored block `00 00 ff ff` that
/// RFC 7692 §7.2.1 mandates. Decompression consumes that trailing block and
/// produces no output for it. Context takeover is the default;
/// `*_no_context_takeover` resets the codec per message. A peer that ends its
/// stream with `BFINAL` is also handled — the codec resets itself when it
/// observes `Status::StreamEnd`.
pub struct PermessageDeflate {
    role: DeflateRole,
    compressor: Compress,
    decompressor: Decompress,
    /// Our compressor resets its context after every message.
    compressor_no_ctx: bool,
    /// The peer's compressor resets its context after every message.
    decompressor_no_ctx: bool,
    params: PermessageDeflateParams,
    /// Reusable compression scratch (avoids a 32 KiB allocation per message).
    deflate_scratch: Vec<u8>,
    /// Reusable decompression scratch.
    inflate_scratch: Vec<u8>,
    /// Reusable receive buffer holding `payload + 00 00 ff ff`.
    inflate_input: Vec<u8>,
}

impl PermessageDeflate {
    /// Build a codec for `role` from negotiated `params`.
    ///
    /// The compressor always uses the full 32 KiB window (flate2's default
    /// backend cannot restrict it — see [`PermessageDeflate::supports`]); the
    /// decompressor likewise uses a 15-bit window, a safe superset of any
    /// window the peer may compress with. Context takeover is the default;
    /// `*_no_context_takeover` resets the codec after every message.
    pub fn new(params: &PermessageDeflateParams, role: DeflateRole) -> Self {
        let (compressor_no_ctx, decompressor_no_ctx) = match role {
            DeflateRole::Client => (
                params.client_no_context_takeover,
                params.server_no_context_takeover,
            ),
            DeflateRole::Server => (
                params.server_no_context_takeover,
                params.client_no_context_takeover,
            ),
        };
        Self {
            role,
            compressor: Compress::new(Compression::default(), false),
            decompressor: Decompress::new(false),
            compressor_no_ctx,
            decompressor_no_ctx,
            params: params.clone(),
            deflate_scratch: vec![0u8; 32 * 1024],
            inflate_scratch: vec![0u8; 32 * 1024],
            inflate_input: Vec::new(),
        }
    }

    /// Whether these parameters can be honoured for `role`.
    ///
    /// The only restriction flate2's default backend imposes is that the
    /// compressor cannot shrink its 32 KiB window: a negotiated
    /// `client_max_window_bits` (as the client) or `server_max_window_bits`
    /// (as the server) below 15 makes this return `false`, and the caller must
    /// decline the connection per RFC 7692 §7.1.2.1. The decompressor side is
    /// unrestricted — a 15-bit window decodes any smaller-window stream.
    pub fn supports(params: &PermessageDeflateParams, role: DeflateRole) -> bool {
        let bits = match role {
            DeflateRole::Client => params.client_max_window_bits,
            DeflateRole::Server => params.server_max_window_bits,
        };
        matches!(bits, None | Some(15))
    }

    pub fn role(&self) -> DeflateRole {
        self.role
    }

    pub fn params(&self) -> &PermessageDeflateParams {
        &self.params
    }

    /// Compress one message payload (RFC 7692 §7.2.1).
    ///
    /// The `Sync` flush byte-aligns the stream and emits an empty stored block
    /// (`00 00 00 ff ff`: header octet, `LEN=0`, `NLEN=0xffff`). RFC 7692
    /// §7.2.1 step 3 then requires the trailing four octets `00 00 ff ff` to be
    /// **removed** — the receiver re-appends them (§7.2.2 step 1). Leaving them
    /// on the wire is not harmless: a conformant peer appends its own copy, and
    /// the inflater then reads a truncated stored-block header that runs off the
    /// end of the payload and swallows the *next* message's bytes.
    pub fn compress_message(&mut self, data: &[u8]) -> Result<Vec<u8>, NetError> {
        let mut out = deflate_all(
            &mut self.compressor,
            &mut self.deflate_scratch,
            data,
            FlushCompress::Sync,
        )?;
        strip_tail_marker(&mut out);
        if self.compressor_no_ctx {
            self.compressor.reset();
        }
        Ok(out)
    }

    /// Decompress one message payload (RFC 7692 §7.2.2).
    ///
    /// Step 1 of the RFC's algorithm appends `00 00 ff ff` before inflating.
    /// A trailing marker is stripped first if the peer sent one anyway: a
    /// conformant payload can never end with those octets, because its last
    /// octet holds the `BTYPE=00` header bits in its low three bits (RFC 7692
    /// §7.2.1 step 3) and `0xff` has all three set. Stripping therefore only
    /// ever fires on a non-conformant peer and keeps the stream in step.
    pub fn decompress_message(&mut self, data: &[u8]) -> Result<Vec<u8>, NetError> {
        let mut buf = std::mem::take(&mut self.inflate_input);
        buf.clear();
        buf.extend_from_slice(data);
        strip_tail_marker(&mut buf);
        buf.extend_from_slice(&DEFLATE_EMPTY_BLOCK);
        let result = inflate_all(&mut self.decompressor, &mut self.inflate_scratch, &buf);
        self.inflate_input = buf;
        let (out, stream_end) = result?;
        if stream_end || self.decompressor_no_ctx {
            // Peer ended the stream (BFINAL) or negotiated no context takeover.
            self.decompressor.reset(false);
        }
        Ok(out)
    }
}

/// Remove the trailing `00 00 ff ff` (`LEN=0`, `NLEN=0xffff`) from `buf`.
///
/// RFC 7692 §7.2.1 step 3 strips these four octets from every compressed
/// message; §7.2.2 step 1 appends them back before inflating.
fn strip_tail_marker(buf: &mut Vec<u8>) {
    if buf.len() >= DEFLATE_EMPTY_BLOCK.len() && buf.ends_with(&DEFLATE_EMPTY_BLOCK) {
        let new_len = buf.len() - DEFLATE_EMPTY_BLOCK.len();
        buf.truncate(new_len);
    }
}

/// Compress `data` to completion using a caller-owned scratch buffer.
///
/// `compress_vec` writes into the Vec's *spare capacity* without growing it,
/// so a fixed-buffer loop is used instead — it cannot silently truncate.
fn deflate_all(
    compressor: &mut Compress,
    scratch: &mut [u8],
    data: &[u8],
    flush: FlushCompress,
) -> Result<Vec<u8>, NetError> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 2 + 128);
    let mut in_pos = 0usize;
    loop {
        let before_in = compressor.total_in();
        let before_out = compressor.total_out();
        let status = compressor
            .compress(&data[in_pos..], scratch, flush)
            .map_err(|e| NetError::MalformedHttp(format!("deflate: {e}")))?;
        let consumed = (compressor.total_in() - before_in) as usize;
        let produced = (compressor.total_out() - before_out) as usize;
        let n = produced.min(scratch.len());
        out.extend_from_slice(&scratch[..n]);
        in_pos += consumed;
        if in_pos >= data.len() && (produced < scratch.len() || status == Status::StreamEnd) {
            return Ok(out);
        }
        if consumed == 0 && produced == 0 {
            return Ok(out);
        }
    }
}

/// Inflate `data` to completion. Returns `(output, saw_stream_end)`.
fn inflate_all(
    decompressor: &mut Decompress,
    scratch: &mut [u8],
    data: &[u8],
) -> Result<(Vec<u8>, bool), NetError> {
    let mut out = Vec::with_capacity(data.len().saturating_mul(2) + 64);
    let mut in_pos = 0usize;
    loop {
        let before_in = decompressor.total_in();
        let before_out = decompressor.total_out();
        let status = decompressor
            .decompress(&data[in_pos..], scratch, FlushDecompress::None)
            .map_err(|e| NetError::MalformedHttp(format!("inflate: {e}")))?;
        let consumed = (decompressor.total_in() - before_in) as usize;
        let produced = (decompressor.total_out() - before_out) as usize;
        let n = produced.min(scratch.len());
        out.extend_from_slice(&scratch[..n]);
        in_pos += consumed;
        if status == Status::StreamEnd {
            return Ok((out, true));
        }
        if in_pos >= data.len() && produced < scratch.len() {
            return Ok((out, false));
        }
        if consumed == 0 && produced == 0 {
            return Ok((out, false));
        }
    }
}

/// WebSocket client configuration.
#[derive(Debug, Clone)]
pub struct WsConfig {
    pub url: Url,
    pub protocols: Vec<String>,
    /// Extra extension offers appended after the built-in permessage-deflate
    /// offer (RFC 6455 §4.1 / RFC 7692 §5.1).
    pub extensions: Vec<String>,
    pub headers: Headers,
    pub mask_outgoing: bool, // Client MUST mask per RFC 6455
    pub max_frame_size: usize,
    pub max_message_size: usize,
    /// Offer permessage-deflate (RFC 7692). Chrome/Firefox always offer it;
    /// on by default for fingerprint parity.
    pub permessage_deflate: bool,
}

impl WsConfig {
    pub fn new(url: Url) -> Self {
        Self {
            url,
            protocols: Vec::new(),
            extensions: Vec::new(),
            headers: Headers::new(),
            mask_outgoing: true,
            max_frame_size: DEFAULT_MAX_FRAME_SIZE,
            max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
            permessage_deflate: true,
        }
    }
}

/// WebSocket client state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsState {
    Connecting,
    Open,
    Closing,
    Closed,
}

/// WebSocket client.
pub struct WsClient {
    config: WsConfig,
    state: WsState,
    /// The `Sec-WebSocket-Key` we sent, for accept verification (§4.2.2).
    sent_key: Option<String>,
    /// Negotiated permessage-deflate codec (RFC 7692).
    deflate: Option<PermessageDeflate>,
    /// Negotiated extension parameters (introspection).
    deflate_params: Option<PermessageDeflateParams>,
    /// Buffered fragments of the message in progress (raw, maybe compressed).
    message_buffer: Vec<u8>,
    /// Opcode of the fragmented message in progress.
    message_opcode: Option<WsOpcode>,
    /// Whether the message in progress is compressed (RSV1 on its first frame).
    message_compressed: bool,
    /// Close code received from the peer.
    close_code: Option<CloseCode>,
    /// Raw close code received from the peer (preserves 3000..=4999).
    close_code_raw: Option<u16>,
    /// Close reason received from the peer.
    close_reason: String,
    /// Close code that describes the last protocol failure (for the caller to
    /// send before dropping the connection).
    fail_code: Option<CloseCode>,
    /// Whether *we* already put a close frame on the wire (either we initiated
    /// the close or we echoed the peer's). Guards the echo-once rule.
    close_sent: bool,
}

impl WsClient {
    pub fn new(config: WsConfig) -> Self {
        Self {
            config,
            state: WsState::Connecting,
            sent_key: None,
            deflate: None,
            deflate_params: None,
            message_buffer: Vec::new(),
            message_opcode: None,
            message_compressed: false,
            close_code: None,
            close_code_raw: None,
            close_reason: String::new(),
            fail_code: None,
            close_sent: false,
        }
    }

    /// Build the HTTP upgrade request (RFC 6455 §4.1).
    ///
    /// Records the generated key so the `Sec-WebSocket-Accept` of the response
    /// can be verified.
    pub fn build_upgrade_request(&mut self) -> Result<Vec<u8>, NetError> {
        let mut headers = self.config.headers.clone();
        if headers.get("Host").is_none() {
            let host = self
                .config
                .url
                .host_str()
                .ok_or_else(|| NetError::InvalidUrl("websocket url has no host".into()))?;
            let host_header = match self.config.url.port() {
                Some(p) => format!("{host}:{p}"),
                None => host.to_string(),
            };
            headers.append("Host", host_header);
        }
        headers.append("Upgrade", "websocket");
        headers.append("Connection", "Upgrade");
        headers.append("Sec-WebSocket-Version", "13");
        let key = generate_ws_key();
        headers.append("Sec-WebSocket-Key", &key);
        if !self.config.protocols.is_empty() {
            headers.append("Sec-WebSocket-Protocol", &self.config.protocols.join(", "));
        }
        let mut offers: Vec<String> = Vec::new();
        if self.config.permessage_deflate {
            offers.push(PERMESSAGE_DEFLATE_OFFER.to_string());
        }
        offers.extend(self.config.extensions.iter().cloned());
        if !offers.is_empty() {
            headers.append("Sec-WebSocket-Extensions", &offers.join(", "));
        }

        let request = format!(
            "GET {} HTTP/1.1\r\n{}\r\n",
            self.config.url.path(),
            headers.to_raw()
        );
        self.sent_key = Some(key);
        Ok(request.into_bytes())
    }

    /// Process upgrade response (RFC 6455 §4.2.2 + RFC 7692 §5.1).
    pub fn process_upgrade_response(
        &mut self,
        status: u16,
        headers: &Headers,
    ) -> Result<(), NetError> {
        if status != 101 {
            return Err(NetError::MalformedHttp(format!(
                "WebSocket upgrade failed: {status}"
            )));
        }
        if !headers
            .get("Upgrade")
            .map(|v| v.eq_ignore_ascii_case("websocket"))
            .unwrap_or(false)
        {
            return Err(NetError::MalformedHttp("missing Upgrade: websocket".into()));
        }
        if !headers
            .get("Connection")
            .map(|v| v.to_ascii_lowercase().contains("upgrade"))
            .unwrap_or(false)
        {
            return Err(NetError::MalformedHttp(
                "missing Connection: upgrade".into(),
            ));
        }
        let accept = headers
            .get("Sec-WebSocket-Accept")
            .ok_or_else(|| NetError::MalformedHttp("missing Sec-WebSocket-Accept".into()))?;
        let key = self
            .sent_key
            .as_deref()
            .ok_or_else(|| NetError::MalformedHttp("no Sec-WebSocket-Key recorded".into()))?;
        let expected = compute_ws_accept(key);
        if accept != expected {
            return Err(NetError::MalformedHttp(
                "Sec-WebSocket-Accept does not match the sent key".into(),
            ));
        }

        // RFC 7692 §5.1: accept the permessage-deflate offer if the server
        // echoed it (possibly with parameters), across any number of headers.
        let mut negotiated: Option<PermessageDeflateParams> = None;
        for value in headers.get_all("Sec-WebSocket-Extensions") {
            if let Some(params) = parse_permessage_deflate(value) {
                negotiated = Some(params);
                break;
            }
        }
        match negotiated {
            Some(params) => {
                if !self.config.permessage_deflate {
                    return Err(NetError::MalformedHttp(
                        "server negotiated permessage-deflate that the client did not offer".into(),
                    ));
                }
                if !PermessageDeflate::supports(&params, DeflateRole::Client) {
                    return Err(NetError::MalformedHttp(format!(
                        "unsupported permessage-deflate parameters: {params:?}"
                    )));
                }
                self.deflate = Some(PermessageDeflate::new(&params, DeflateRole::Client));
                self.deflate_params = Some(params);
            }
            None => {
                self.deflate = None;
                self.deflate_params = None;
            }
        }
        self.state = WsState::Open;
        Ok(())
    }

    /// Send a frame, enforcing client-side masking (RFC 6455 §5.1).
    ///
    /// A close frame may be sent exactly once per connection (either because we
    /// initiated the close or because we echoed the peer's).
    pub fn send_frame<W: Write>(
        &mut self,
        mut frame: WsFrame,
        writer: &mut W,
    ) -> Result<(), NetError> {
        if self.close_sent {
            return Err(NetError::MalformedHttp(
                "close frame already sent on this connection".into(),
            ));
        }
        if self.config.mask_outgoing && !frame.masked {
            frame.masking_key = rand_u32().to_be_bytes();
            frame.masked = true;
        }
        frame.write_to(writer)?;
        if frame.opcode == WsOpcode::Close {
            self.close_sent = true;
            self.state = WsState::Closing;
        }
        Ok(())
    }

    /// Send a text or binary message, compressing it when permessage-deflate
    /// was negotiated and fragmenting it when it exceeds `max_frame_size`
    /// (RFC 6455 §5.4; RSV1 rides on the first frame only).
    pub fn send_message<W: Write>(
        &mut self,
        opcode: WsOpcode,
        payload: &[u8],
        writer: &mut W,
    ) -> Result<(), NetError> {
        if opcode != WsOpcode::Text && opcode != WsOpcode::Binary {
            return Err(NetError::MalformedHttp(
                "send_message requires a text or binary opcode".into(),
            ));
        }
        if opcode == WsOpcode::Text && std::str::from_utf8(payload).is_err() {
            return Err(NetError::MalformedHttp(
                "text payload is not valid UTF-8".into(),
            ));
        }
        if self.state != WsState::Open {
            return Err(NetError::MalformedHttp("WebSocket is not open".into()));
        }
        let (data, rsv1) = match self.deflate.as_mut() {
            Some(codec) => (codec.compress_message(payload)?, true),
            None => (payload.to_vec(), false),
        };
        let chunk_max = self.config.max_frame_size.max(1);
        if data.len() <= chunk_max {
            let frame =
                WsFrame::new_data_frame(opcode, true, rsv1, data, self.config.mask_outgoing);
            return self.send_frame(frame, writer);
        }
        let mut first = true;
        let mut offset = 0usize;
        while offset < data.len() {
            let end = (offset + chunk_max).min(data.len());
            let fin = end == data.len();
            // RFC 6455 §5.4: only the first fragment carries the data opcode.
            let frame_opcode = if first {
                opcode
            } else {
                WsOpcode::Continuation
            };
            let frame = WsFrame::new_data_frame(
                frame_opcode,
                fin,
                rsv1 && first,
                data[offset..end].to_vec(),
                self.config.mask_outgoing,
            );
            self.send_frame(frame, writer)?;
            offset = end;
            first = false;
        }
        Ok(())
    }

    pub fn send_text<W: Write>(&mut self, payload: &str, writer: &mut W) -> Result<(), NetError> {
        self.send_message(WsOpcode::Text, payload.as_bytes(), writer)
    }

    pub fn send_binary<W: Write>(
        &mut self,
        payload: &[u8],
        writer: &mut W,
    ) -> Result<(), NetError> {
        self.send_message(WsOpcode::Binary, payload, writer)
    }

    pub fn send_ping<W: Write>(&mut self, payload: &[u8], writer: &mut W) -> Result<(), NetError> {
        self.send_frame(
            WsFrame::new_ping(payload.to_vec(), self.config.mask_outgoing),
            writer,
        )
    }

    pub fn send_close<W: Write>(
        &mut self,
        code: CloseCode,
        reason: &str,
        writer: &mut W,
    ) -> Result<(), NetError> {
        self.send_frame(
            WsFrame::new_close(code, reason.to_string(), self.config.mask_outgoing),
            writer,
        )
    }

    /// Receive and process a frame.
    ///
    /// Returns the frame the caller must write back (pong for a ping, close
    /// echo for a close) or the reassembled message; `Ok(None)` means "nothing
    /// to send" (message fragment, unsolicited pong).
    pub fn receive_frame<R: Read>(&mut self, reader: &mut R) -> Result<Option<WsFrame>, NetError> {
        // The close handshake completed (or we already echoed the peer's
        // close): no further frames are legal on this connection.
        if self.state == WsState::Closed {
            return Err(NetError::MalformedHttp(
                "frame received after the close handshake".into(),
            ));
        }
        let frame =
            WsFrame::decode_with_limit(reader, self.config.max_frame_size).map_err(|e| {
                if self.fail_code.is_none() {
                    self.fail_code = Some(CloseCode::ProtocolError);
                }
                e
            })?;

        // RFC 6455 §5.1: a server MUST NOT mask frames it sends.
        if frame.masked {
            return Err(self.fail(
                CloseCode::ProtocolError,
                "server-to-client frame must not be masked",
            ));
        }
        // RFC 6455 §5.2: RSV2/RSV3 require a negotiated extension.
        if frame.rsv2 || frame.rsv3 {
            return Err(self.fail(
                CloseCode::ProtocolError,
                "RSV2/RSV3 set without a negotiated extension",
            ));
        }

        if frame.opcode.is_control() {
            if frame.rsv1 {
                return Err(self.fail(CloseCode::ProtocolError, "control frame with RSV1 set"));
            }
            return match frame.opcode {
                WsOpcode::Close => self.handle_close(frame),
                WsOpcode::Ping => {
                    // RFC 6455 §5.5.2: pong echoes the ping's payload.
                    Ok(Some(WsFrame::new_pong(
                        frame.payload,
                        self.config.mask_outgoing,
                    )))
                }
                WsOpcode::Pong => Ok(None),
                _ => unreachable!("control opcodes are 0x8..=0xA"),
            };
        }

        // Data frames.
        if frame.rsv1 && self.deflate.is_none() {
            return Err(self.fail(
                CloseCode::ProtocolError,
                "RSV1 set without permessage-deflate",
            ));
        }
        match frame.opcode {
            WsOpcode::Text | WsOpcode::Binary => {
                if self.message_opcode.is_some() {
                    // RFC 6455 §5.4: only continuation frames may follow the
                    // first fragment of a message.
                    return Err(self.fail(
                        CloseCode::ProtocolError,
                        "new data frame during a fragmented message",
                    ));
                }
                if !frame.fin {
                    self.message_opcode = Some(frame.opcode);
                    self.message_compressed = frame.rsv1;
                    self.message_buffer = frame.payload;
                    self.enforce_message_size()?;
                    return Ok(None);
                }
                let payload = self.inflate_if_needed(frame.rsv1, frame.payload)?;
                self.complete_message(frame.opcode, payload)
            }
            WsOpcode::Continuation => {
                let Some(start) = self.message_opcode else {
                    return Err(
                        self.fail(CloseCode::ProtocolError, "unexpected continuation frame")
                    );
                };
                if frame.rsv1 {
                    return Err(
                        self.fail(CloseCode::ProtocolError, "RSV1 set on a continuation frame")
                    );
                }
                self.message_buffer.extend_from_slice(&frame.payload);
                self.enforce_message_size()?;
                if !frame.fin {
                    return Ok(None);
                }
                let compressed = self.message_compressed;
                self.message_opcode = None;
                self.message_compressed = false;
                let raw = std::mem::take(&mut self.message_buffer);
                let payload = self.inflate_if_needed(compressed, raw)?;
                self.complete_message(start, payload)
            }
            _ => unreachable!("data opcodes are 0x0..=0x2"),
        }
    }

    /// Handle a received close frame (RFC 6455 §5.5.1).
    fn handle_close(&mut self, frame: WsFrame) -> Result<Option<WsFrame>, NetError> {
        if frame.payload.len() == 1 {
            return Err(self.fail(
                CloseCode::ProtocolError,
                "close payload must be empty or at least 2 bytes",
            ));
        }
        let (code, raw) = if frame.payload.len() >= 2 {
            let raw = u16::from_be_bytes([frame.payload[0], frame.payload[1]]);
            if let Err(e) = validate_received_close_code(raw) {
                self.fail_code = Some(CloseCode::ProtocolError);
                return Err(e);
            }
            (CloseCode::from_u16(raw), Some(raw))
        } else {
            (CloseCode::NoStatus, None)
        };
        let reason = if frame.payload.len() > 2 {
            std::str::from_utf8(&frame.payload[2..])
                .map_err(|_| {
                    self.fail(CloseCode::ProtocolError, "close reason is not valid UTF-8")
                })?
                .to_string()
        } else {
            String::new()
        };
        self.close_code = Some(code);
        self.close_code_raw = raw;
        self.close_reason = reason;
        self.state = WsState::Closed;
        // Echo the close exactly once (RFC 6455 §5.5.1): if we already put a
        // close frame on the wire there is nothing left to send. `close_sent`
        // is deliberately *not* set here — the caller still has to write the
        // echo we hand back, and `send_frame` records it at that point.
        if self.close_sent {
            Ok(None)
        } else {
            Ok(Some(WsFrame::new_close_raw(
                frame.payload,
                self.config.mask_outgoing,
            )))
        }
    }

    /// Finish a reassembled message: UTF-8 validation for text (RFC 6455 §5.6).
    fn complete_message(
        &mut self,
        opcode: WsOpcode,
        payload: Vec<u8>,
    ) -> Result<Option<WsFrame>, NetError> {
        if opcode == WsOpcode::Text && std::str::from_utf8(&payload).is_err() {
            return Err(self.fail(CloseCode::InvalidPayload, "text message is not valid UTF-8"));
        }
        Ok(Some(WsFrame {
            fin: true,
            rsv1: false,
            rsv2: false,
            rsv3: false,
            opcode,
            masked: false,
            masking_key: [0; 4],
            payload,
        }))
    }

    /// Inflate a compressed message when RSV1 was set on its first frame.
    fn inflate_if_needed(&mut self, compressed: bool, data: Vec<u8>) -> Result<Vec<u8>, NetError> {
        if !compressed {
            return Ok(data);
        }
        if self.deflate.is_none() {
            return Err(self.fail(
                CloseCode::ProtocolError,
                "RSV1 set without permessage-deflate",
            ));
        }
        let out = self
            .deflate
            .as_mut()
            .expect("deflate present")
            .decompress_message(&data)?;
        if out.len() > self.config.max_message_size {
            self.fail_code = Some(CloseCode::MessageTooBig);
            return Err(NetError::MalformedHttp(
                "decompressed message exceeds max_message_size".into(),
            ));
        }
        Ok(out)
    }

    /// Bound the reassembly buffer (RFC 6455 §5.4 / DoS hardening).
    fn enforce_message_size(&mut self) -> Result<(), NetError> {
        if self.message_buffer.len() > self.config.max_message_size {
            self.fail_code = Some(CloseCode::MessageTooBig);
            self.message_buffer = Vec::new();
            self.message_opcode = None;
            self.message_compressed = false;
            return Err(NetError::MalformedHttp(
                "message exceeds max_message_size".into(),
            ));
        }
        Ok(())
    }

    fn fail(&mut self, code: CloseCode, msg: &str) -> NetError {
        self.fail_code = Some(code);
        NetError::MalformedHttp(msg.to_string())
    }

    pub fn state(&self) -> WsState {
        self.state
    }

    pub fn close_code(&self) -> Option<CloseCode> {
        self.close_code
    }

    /// Raw close code received from the peer (preserves 3000..=4999).
    pub fn close_code_raw(&self) -> Option<u16> {
        self.close_code_raw
    }

    pub fn close_reason(&self) -> &str {
        &self.close_reason
    }

    /// Close code describing the last protocol failure, if any.
    pub fn fail_code(&self) -> Option<CloseCode> {
        self.fail_code
    }

    /// Whether permessage-deflate was negotiated for this connection.
    pub fn is_compressed(&self) -> bool {
        self.deflate.is_some()
    }

    /// Negotiated extension parameters, if any.
    pub fn deflate_params(&self) -> Option<&PermessageDeflateParams> {
        self.deflate_params.as_ref()
    }
}

/// Generate a random Sec-WebSocket-Key (16 bytes base64).
fn generate_ws_key() -> String {
    let bytes: [u8; 16] = rand_bytes_16();
    base64_encode(&bytes)
}

/// Compute Sec-WebSocket-Accept from key (RFC 6455 §4.2.2).
fn compute_ws_accept(key: &str) -> String {
    const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
    let mut input = Vec::new();
    input.extend_from_slice(key.as_bytes());
    input.extend_from_slice(GUID.as_bytes());
    let hash = sha1_hash(&input);
    base64_encode(&hash)
}

/// Minimal SHA-1 implementation (RFC 3174).
fn sha1_hash(input: &[u8]) -> [u8; 20] {
    // Initial hash values
    let mut h = [
        0x67452301u32,
        0xEFCDAB89,
        0x98BADCFE,
        0x10325476,
        0xC3D2E1F0,
    ];

    // Pre-processing: padding
    let mut msg = Vec::from(input);
    let original_len = msg.len() as u64;
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    // Append length in bits as big-endian 64-bit
    let bit_len = original_len * 8;
    msg.extend_from_slice(&bit_len.to_be_bytes());

    // Process each 512-bit chunk
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        // Load 16 32-bit words
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        // Extend to 80 words
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let mut a = h[0];
        let mut b = h[1];
        let mut c = h[2];
        let mut d = h[3];
        let mut e = h[4];

        for i in 0..80 {
            let (f, k) = if i < 20 {
                ((b & c) | (!b & d), 0x5A827999)
            } else if i < 40 {
                (b ^ c ^ d, 0x6ED9EBA1)
            } else if i < 60 {
                ((b & c) | (b & d) | (c & d), 0x8F1BBCDC)
            } else {
                (b ^ c ^ d, 0xCA62C1D6)
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(w[i]);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for i in 0..5 {
        out[i * 4..i * 4 + 4].copy_from_slice(&h[i].to_be_bytes());
    }
    out
}

/// Base64 encoding (no external crate).
fn base64_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i + 2 < input.len() {
        let b1 = input[i];
        let b2 = input[i + 1];
        let b3 = input[i + 2];
        out.push(ALPHABET[(b1 >> 2) as usize] as char);
        out.push(ALPHABET[((b1 & 0x03) << 4 | b2 >> 4) as usize] as char);
        out.push(ALPHABET[((b2 & 0x0F) << 2 | b3 >> 6) as usize] as char);
        out.push(ALPHABET[(b3 & 0x3F) as usize] as char);
        i += 3;
    }
    let remaining = input.len() - i;
    if remaining == 1 {
        let b1 = input[i];
        out.push(ALPHABET[(b1 >> 2) as usize] as char);
        out.push(ALPHABET[((b1 & 0x03) << 4) as usize] as char);
        out.push('=');
        out.push('=');
    } else if remaining == 2 {
        let b1 = input[i];
        let b2 = input[i + 1];
        out.push(ALPHABET[(b1 >> 2) as usize] as char);
        out.push(ALPHABET[((b1 & 0x03) << 4 | b2 >> 4) as usize] as char);
        out.push(ALPHABET[((b2 & 0x0F) << 2) as usize] as char);
        out.push('=');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    const REPEAT: &str = "the quick brown fox jumps over the lazy dog. ";

    // ---------------------------------------------------------------- helpers

    /// Read from a socket until the end of an HTTP header block (CRLFCRLF).
    fn read_head(stream: &mut TcpStream) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            stream.read_exact(&mut byte).expect("head read");
            buf.push(byte[0]);
            if buf.len() >= 4 && &buf[buf.len() - 4..] == b"\r\n\r\n" {
                return buf;
            }
        }
    }

    /// Split a raw response head into `(status line, headers)`.
    fn parse_head(head: &[u8]) -> (String, Headers) {
        let text = String::from_utf8(head.to_vec()).unwrap();
        let mut lines = text.split("\r\n");
        let status = lines.next().unwrap().to_string();
        let rest = lines.collect::<Vec<_>>().join("\r\n");
        let (headers, _) = Headers::parse_block(rest.as_bytes())
            .expect("parse_block")
            .expect("complete head");
        (status, headers)
    }

    /// Pull `Sec-WebSocket-Key` out of a raw upgrade request.
    fn extract_key(request: &[u8]) -> String {
        let text = String::from_utf8(request.to_vec()).unwrap();
        for line in text.split("\r\n") {
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("sec-websocket-key") {
                    return value.trim().to_string();
                }
            }
        }
        panic!("no Sec-WebSocket-Key in request");
    }

    /// Build a client that has already completed the upgrade handshake against
    /// a synthetic 101 response carrying `ext` (no socket involved).
    fn negotiated_client(ext: &str, config: WsConfig) -> WsClient {
        let mut client = WsClient::new(config);
        let request = client.build_upgrade_request().unwrap();
        let key = extract_key(&request);
        let mut headers = Headers::new();
        headers.append("Upgrade", "websocket");
        headers.append("Connection", "Upgrade");
        headers.append("Sec-WebSocket-Accept", compute_ws_accept(&key));
        if !ext.is_empty() {
            headers.append("Sec-WebSocket-Extensions", ext);
        }
        client.process_upgrade_response(101, &headers).unwrap();
        client
    }

    fn loopback_config() -> WsConfig {
        WsConfig::new(Url::parse("ws://127.0.0.1/").unwrap())
    }

    /// Decode every frame in `bytes` (server-side view: client frames arrive
    /// masked and are unmasked by `decode`).
    fn decode_all(bytes: &[u8]) -> Vec<WsFrame> {
        let mut cursor = Cursor::new(bytes.to_vec());
        let mut out = Vec::new();
        while (cursor.position() as usize) < bytes.len() {
            out.push(WsFrame::decode(&mut cursor).unwrap());
        }
        out
    }

    fn data_frame(opcode: WsOpcode, fin: bool, rsv1: bool, payload: &[u8]) -> WsFrame {
        WsFrame {
            fin,
            rsv1,
            rsv2: false,
            rsv3: false,
            opcode,
            masked: false,
            masking_key: [0; 4],
            payload: payload.to_vec(),
        }
    }

    /// Feed every frame in `frames` to `client` and return the last reply it
    /// produced (`None` when the last frame produced nothing to send).
    fn feed(client: &mut WsClient, frames: &[WsFrame]) -> Result<Option<WsFrame>, NetError> {
        let mut bytes = Vec::new();
        for f in frames {
            bytes.extend_from_slice(&f.encode());
        }
        let total = bytes.len();
        let mut cursor = Cursor::new(bytes);
        let mut last = None;
        while (cursor.position() as usize) < total {
            last = Some(client.receive_frame(&mut cursor)?);
        }
        Ok(last.flatten())
    }

    // ------------------------------------------------------- framing: encode

    #[test]
    fn ws_frame_encode_decode_text() {
        let frame = WsFrame::new_text("hello".into(), false);
        let encoded = frame.encode();
        let mut cursor = Cursor::new(encoded);
        let decoded = WsFrame::decode(&mut cursor).unwrap();
        assert_eq!(decoded.opcode, WsOpcode::Text);
        assert_eq!(decoded.payload, b"hello");
        assert!(decoded.fin);
    }

    #[test]
    fn ws_frame_encode_decode_binary() {
        let frame = WsFrame::new_binary(vec![1, 2, 3, 4, 5], false);
        let encoded = frame.encode();
        let mut cursor = Cursor::new(encoded);
        let decoded = WsFrame::decode(&mut cursor).unwrap();
        assert_eq!(decoded.opcode, WsOpcode::Binary);
        assert_eq!(decoded.payload, vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn ws_frame_masking() {
        let frame = WsFrame::new_text("hello".into(), true);
        let encoded = frame.encode();
        assert!(encoded[1] & 0x80 != 0);
        let mut cursor = Cursor::new(encoded);
        let decoded = WsFrame::decode(&mut cursor).unwrap();
        assert_eq!(decoded.payload, b"hello");
        assert!(decoded.masked);
    }

    #[test]
    fn ws_frame_ping_pong() {
        let ping = WsFrame::new_ping(vec![1, 2, 3, 4], false);
        let mut cursor = Cursor::new(ping.encode());
        let decoded = WsFrame::decode(&mut cursor).unwrap();
        assert_eq!(decoded.opcode, WsOpcode::Ping);

        let pong = WsFrame::new_pong(vec![1, 2, 3, 4], false);
        let mut cursor = Cursor::new(pong.encode());
        let decoded = WsFrame::decode(&mut cursor).unwrap();
        assert_eq!(decoded.opcode, WsOpcode::Pong);
    }

    #[test]
    fn ws_frame_close() {
        let close = WsFrame::new_close(CloseCode::Normal, "bye".into(), false);
        let mut cursor = Cursor::new(close.encode());
        let decoded = WsFrame::decode(&mut cursor).unwrap();
        assert_eq!(decoded.opcode, WsOpcode::Close);
        assert_eq!(decoded.payload[0], 0x03); // 1000 >> 8
        assert_eq!(decoded.payload[1], 0xE8); // 1000 & 0xFF
        assert_eq!(&decoded.payload[2..], b"bye");
    }

    #[test]
    fn base64_encode_test() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn ws_close_codes() {
        assert_eq!(CloseCode::from_u16(1000), CloseCode::Normal);
        assert_eq!(CloseCode::from_u16(1001), CloseCode::GoingAway);
        assert_eq!(CloseCode::from_u16(1006), CloseCode::AbnormalClosure);
        assert_eq!(CloseCode::from_u16(9999), CloseCode::ProtocolError); // unknown
    }

    #[test]
    fn ws_accept_rfc6455_vector() {
        // RFC 6455 §1.3 worked example.
        assert_eq!(
            compute_ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn ws_upgrade_request() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/chat").unwrap()));
        let req = client.build_upgrade_request().unwrap();
        let req_str = String::from_utf8(req).unwrap();
        assert!(req_str.starts_with("GET /chat HTTP/1.1\r\n"));
        assert!(req_str.contains("Upgrade: websocket\r\n"));
        assert!(req_str.contains("Connection: Upgrade\r\n"));
        assert!(req_str.contains("Sec-WebSocket-Version: 13\r\n"));
        assert!(req_str.contains("Sec-WebSocket-Key: "));
        // RFC 6455 §4.1 requires Host; permessage-deflate is offered by default.
        assert!(req_str.contains("Host: example.com\r\n"));
        assert!(req_str
            .contains("Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits\r\n"));
        // The key we sent must be remembered for accept verification.
        assert!(client.sent_key.is_some());
    }

    #[test]
    fn ws_upgrade_request_keeps_port_in_host() {
        let mut client = WsClient::new(WsConfig::new(
            Url::parse("ws://example.com:8080/chat").unwrap(),
        ));
        let req = client.build_upgrade_request().unwrap();
        assert!(String::from_utf8(req)
            .unwrap()
            .contains("Host: example.com:8080\r\n"));
    }

    #[test]
    fn ws_upgrade_request_can_disable_deflate() {
        let mut config = WsConfig::new(Url::parse("ws://example.com/").unwrap());
        config.permessage_deflate = false;
        let mut client = WsClient::new(config);
        let req = client.build_upgrade_request().unwrap();
        let text = String::from_utf8(req).unwrap();
        assert!(!text.contains("Sec-WebSocket-Extensions"));
    }

    // ------------------------------------------------------ framing: decode

    #[test]
    fn ws_frame_length_encodings_126_and_127() {
        for len in [126usize, 200, 65535, 65536, 70_000] {
            let frame = WsFrame::new_binary(vec![0xAB; len], false);
            let encoded = frame.encode();
            let len7 = encoded[1] & 0x7F;
            if len <= 125 {
                assert_eq!(len7, len as u8);
            } else if len <= 65535 {
                assert_eq!(len7, 126);
            } else {
                assert_eq!(len7, 127);
            }
            let mut cursor = Cursor::new(encoded);
            let decoded = WsFrame::decode(&mut cursor).unwrap();
            assert_eq!(decoded.payload.len(), len);
        }
    }

    #[test]
    fn ws_frame_rejects_non_minimal_16bit_length() {
        // 5 bytes encoded in the 16-bit form (RFC 6455 §5.2).
        let bytes = [0x82, 0x7E, 0x00, 0x05, 1, 2, 3, 4, 5];
        let mut cursor = Cursor::new(bytes.to_vec());
        assert!(WsFrame::decode(&mut cursor).is_err());
    }

    #[test]
    fn ws_frame_rejects_non_minimal_64bit_length() {
        let mut bytes = vec![0x82, 0x7F];
        bytes.extend_from_slice(&5u64.to_be_bytes());
        bytes.extend_from_slice(&[1, 2, 3, 4, 5]);
        let mut cursor = Cursor::new(bytes);
        assert!(WsFrame::decode(&mut cursor).is_err());
    }

    #[test]
    fn ws_frame_rejects_64bit_high_bit() {
        let mut bytes = vec![0x82, 0x7F];
        bytes.extend_from_slice(&(1u64 << 63).to_be_bytes());
        let mut cursor = Cursor::new(bytes);
        let err = WsFrame::decode(&mut cursor).unwrap_err();
        assert!(err.to_string().contains("high bit"), "{err}");
    }

    #[test]
    fn ws_frame_rejects_huge_length_without_allocating() {
        // 4 GiB declared payload: must fail on the limit, not OOM the process.
        let mut bytes = vec![0x82, 0x7F];
        bytes.extend_from_slice(&(4u64 << 30).to_be_bytes());
        let mut cursor = Cursor::new(bytes);
        let err = WsFrame::decode(&mut cursor).unwrap_err();
        assert!(err.to_string().contains("exceeds max_frame_size"), "{err}");
    }

    #[test]
    fn ws_frame_decode_with_limit_enforced() {
        let frame = WsFrame::new_binary(vec![0u8; 100], false);
        let mut cursor = Cursor::new(frame.encode());
        assert!(WsFrame::decode_with_limit(&mut cursor, 10).is_err());
        let mut cursor = Cursor::new(frame.encode());
        assert!(WsFrame::decode_with_limit(&mut cursor, 100).is_ok());
    }

    #[test]
    fn ws_frame_rejects_fragmented_control_frame() {
        let bytes = [0x08, 0x00]; // Close with FIN=0
        let mut cursor = Cursor::new(bytes.to_vec());
        let err = WsFrame::decode(&mut cursor).unwrap_err();
        assert!(err.to_string().contains("fragmented control"), "{err}");
    }

    #[test]
    fn ws_frame_rejects_oversized_control_payload() {
        // Ping declaring 126 bytes (RFC 6455 §5.5: control frames <= 125).
        let mut bytes = vec![0x89, 0x7E, 0x00, 0x7E];
        bytes.extend_from_slice(&[0u8; 126]);
        let mut cursor = Cursor::new(bytes);
        let err = WsFrame::decode(&mut cursor).unwrap_err();
        assert!(err.to_string().contains("control frame payload"), "{err}");
    }

    #[test]
    fn ws_frame_rejects_reserved_opcodes() {
        for opcode in [0x3u8, 0x4, 0x7, 0xB, 0xF] {
            let bytes = [0x80 | opcode, 0x00];
            let mut cursor = Cursor::new(bytes.to_vec());
            assert!(
                WsFrame::decode(&mut cursor).is_err(),
                "opcode {opcode:#x} must be rejected"
            );
        }
    }

    #[test]
    fn ws_opcode_helpers() {
        assert!(WsOpcode::Text.is_data());
        assert!(WsOpcode::Binary.is_data());
        assert!(WsOpcode::Continuation.is_data());
        assert!(WsOpcode::Close.is_control());
        assert!(WsOpcode::Ping.is_control());
        assert!(WsOpcode::Pong.is_control());
        assert!(WsOpcode::from_u8(0x2).is_some());
        assert!(WsOpcode::from_u8(0xB).is_none());
    }

    // ------------------------------------------------ protocol state machine

    #[test]
    fn ws_fragmented_message() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));

        let frame1 = data_frame(WsOpcode::Text, false, false, b"hel");
        let encoded1 = frame1.encode();
        let mut cursor = Cursor::new(encoded1);
        let result = client.receive_frame(&mut cursor).unwrap();
        assert!(result.is_none()); // Not complete yet

        let frame2 = data_frame(WsOpcode::Continuation, true, false, b"lo");
        let encoded2 = frame2.encode();
        let mut cursor = Cursor::new(encoded2);
        let result = client.receive_frame(&mut cursor).unwrap();
        assert!(result.is_some());
        let complete = result.unwrap();
        assert_eq!(complete.payload, b"hello");
        assert_eq!(complete.opcode, WsOpcode::Text);
    }

    #[test]
    fn ws_fragmented_binary_message() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        let out = feed(
            &mut client,
            &[
                data_frame(WsOpcode::Binary, false, false, b"ab"),
                data_frame(WsOpcode::Continuation, false, false, b"cd"),
                data_frame(WsOpcode::Continuation, true, false, b"ef"),
            ],
        )
        .unwrap()
        .unwrap();
        assert_eq!(out.opcode, WsOpcode::Binary);
        assert_eq!(out.payload, b"abcdef");
    }

    #[test]
    fn ws_ping_gets_pong() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        let reply = feed(
            &mut client,
            &[data_frame(WsOpcode::Ping, true, false, b"pp")],
        )
        .unwrap()
        .unwrap();
        assert_eq!(reply.opcode, WsOpcode::Pong);
        assert_eq!(reply.payload, b"pp");
    }

    #[test]
    fn ws_unsolicited_pong_is_ignored() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        assert!(feed(
            &mut client,
            &[data_frame(WsOpcode::Pong, true, false, b"x")]
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn ws_control_frame_interleaved_between_fragments() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&data_frame(WsOpcode::Text, false, false, b"he").encode());
        bytes.extend_from_slice(&data_frame(WsOpcode::Ping, true, false, b"!").encode());
        bytes.extend_from_slice(&data_frame(WsOpcode::Continuation, true, false, b"llo").encode());
        let mut cursor = Cursor::new(bytes);
        // First the fragment (nothing to send), then the ping's pong, then the
        // reassembled message.
        assert!(client.receive_frame(&mut cursor).unwrap().is_none());
        let pong = client.receive_frame(&mut cursor).unwrap().unwrap();
        assert_eq!(pong.opcode, WsOpcode::Pong);
        let msg = client.receive_frame(&mut cursor).unwrap().unwrap();
        assert_eq!(msg.payload, b"hello");
    }

    #[test]
    fn ws_close_handshake_echoes_once() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        let close = WsFrame::new_close(CloseCode::Normal, "bye".into(), false);
        let echo = feed(&mut client, &[close]).unwrap().unwrap();
        assert_eq!(echo.opcode, WsOpcode::Close);
        assert_eq!(echo.payload, b"\x03\xe8bye");
        assert_eq!(client.state(), WsState::Closed);
        assert_eq!(client.close_code(), Some(CloseCode::Normal));
        assert_eq!(client.close_reason(), "bye");
        // A second close must not be echoed again.
        let err = feed(
            &mut client,
            &[WsFrame::new_close(CloseCode::Normal, "x".into(), false)],
        );
        assert!(err.is_err());
        // And neither may a data frame arrive after the handshake.
        assert!(feed(
            &mut client,
            &[data_frame(WsOpcode::Text, true, false, b"late")]
        )
        .is_err());
    }

    #[test]
    fn ws_close_without_code_is_echoed_verbatim() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        let echo = feed(
            &mut client,
            &[data_frame(WsOpcode::Close, true, false, b"")],
        )
        .unwrap()
        .unwrap();
        assert!(echo.payload.is_empty());
        assert_eq!(client.close_code(), Some(CloseCode::NoStatus));
        assert_eq!(client.close_code_raw(), None);
    }

    #[test]
    fn ws_close_preserves_application_code() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        // 3000..=4999 is the application range (RFC 6455 §7.4.1).
        let raw = feed(
            &mut client,
            &[data_frame(WsOpcode::Close, true, false, &[0x0B, 0xB8])],
        )
        .unwrap()
        .unwrap();
        assert_eq!(raw.payload, vec![0x0B, 0xB8]);
        assert_eq!(client.close_code_raw(), Some(3000));
    }

    #[test]
    fn ws_rejects_one_byte_close_payload() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        let err = feed(
            &mut client,
            &[data_frame(WsOpcode::Close, true, false, b"\x03")],
        );
        assert!(err.is_err());
        assert_eq!(client.fail_code(), Some(CloseCode::ProtocolError));
    }

    #[test]
    fn ws_rejects_close_codes_that_must_not_be_on_the_wire() {
        for code in [1004u16, 1005, 1006, 1015] {
            let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
            let payload = code.to_be_bytes().to_vec();
            let err = feed(
                &mut client,
                &[data_frame(WsOpcode::Close, true, false, &payload)],
            );
            assert!(err.is_err(), "close code {code} must be rejected");
        }
    }

    #[test]
    fn ws_rejects_reserved_and_out_of_range_close_codes() {
        for code in [999u16, 1016, 2000, 2999, 5000, 65535] {
            let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
            let payload = code.to_be_bytes().to_vec();
            assert!(
                feed(
                    &mut client,
                    &[data_frame(WsOpcode::Close, true, false, &payload)]
                )
                .is_err(),
                "close code {code} must be rejected"
            );
        }
    }

    #[test]
    fn ws_rejects_invalid_utf8_close_reason() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        let mut payload = 1000u16.to_be_bytes().to_vec();
        payload.extend_from_slice(&[0xFF, 0xFE]);
        let err = feed(
            &mut client,
            &[data_frame(WsOpcode::Close, true, false, &payload)],
        );
        assert!(err.is_err());
        assert_eq!(client.fail_code(), Some(CloseCode::ProtocolError));
    }

    #[test]
    fn ws_rejects_masked_server_frame() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        // RFC 6455 §5.1: a server MUST NOT mask frames it sends.
        let err = feed(&mut client, &[WsFrame::new_text("hi".into(), true)]);
        assert!(err.is_err());
        assert_eq!(client.fail_code(), Some(CloseCode::ProtocolError));
    }

    #[test]
    fn ws_rejects_rsv2_rsv3_without_extension() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        let mut frame = data_frame(WsOpcode::Text, true, false, b"hi");
        frame.rsv2 = true;
        assert!(feed(&mut client, &[frame]).is_err());

        let mut frame = data_frame(WsOpcode::Text, true, false, b"hi");
        frame.rsv3 = true;
        assert!(feed(&mut client, &[frame]).is_err());
    }

    #[test]
    fn ws_rejects_rsv1_without_deflate() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        let err = feed(
            &mut client,
            &[data_frame(WsOpcode::Text, true, true, b"hi")],
        );
        assert!(err.is_err());
        assert_eq!(client.fail_code(), Some(CloseCode::ProtocolError));
    }

    #[test]
    fn ws_rejects_new_data_frame_during_fragmented_message() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        let mut bytes = data_frame(WsOpcode::Text, false, false, b"he").encode();
        bytes.extend_from_slice(&data_frame(WsOpcode::Binary, true, false, b"llo").encode());
        let mut cursor = Cursor::new(bytes);
        assert!(client.receive_frame(&mut cursor).unwrap().is_none());
        let err = client.receive_frame(&mut cursor);
        assert!(err.is_err());
        assert_eq!(client.fail_code(), Some(CloseCode::ProtocolError));
    }

    #[test]
    fn ws_rejects_unexpected_continuation() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        let err = feed(
            &mut client,
            &[data_frame(WsOpcode::Continuation, true, false, b"x")],
        );
        assert!(err.is_err());
        assert_eq!(client.fail_code(), Some(CloseCode::ProtocolError));
    }

    #[test]
    fn ws_rejects_rsv1_on_continuation_frame() {
        let mut client = negotiated_client("permessage-deflate", loopback_config());
        let mut bytes = data_frame(WsOpcode::Text, false, true, b"he").encode();
        bytes.extend_from_slice(&data_frame(WsOpcode::Continuation, true, true, b"llo").encode());
        let mut cursor = Cursor::new(bytes);
        assert!(client.receive_frame(&mut cursor).unwrap().is_none());
        let err = client.receive_frame(&mut cursor);
        assert!(err.is_err());
        assert_eq!(client.fail_code(), Some(CloseCode::ProtocolError));
    }

    #[test]
    fn ws_rejects_invalid_utf8_text_message() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        let err = feed(
            &mut client,
            &[data_frame(WsOpcode::Text, true, false, &[0xFF, 0xFE])],
        );
        assert!(err.is_err());
        assert_eq!(client.fail_code(), Some(CloseCode::InvalidPayload));
    }

    #[test]
    fn ws_rejects_invalid_utf8_fragmented_text() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        let err = feed(
            &mut client,
            &[
                data_frame(WsOpcode::Text, false, false, &[0xE2, 0x28]),
                data_frame(WsOpcode::Continuation, true, false, &[0xA1]),
            ],
        );
        assert!(err.is_err());
        assert_eq!(client.fail_code(), Some(CloseCode::InvalidPayload));
    }

    #[test]
    fn ws_message_size_limit_enforced() {
        let mut config = WsConfig::new(Url::parse("ws://example.com/").unwrap());
        config.max_message_size = 8;
        let mut client = WsClient::new(config);
        let mut bytes = data_frame(WsOpcode::Text, false, false, b"12345").encode();
        bytes
            .extend_from_slice(&data_frame(WsOpcode::Continuation, true, false, b"67890").encode());
        let mut cursor = Cursor::new(bytes);
        assert!(client.receive_frame(&mut cursor).unwrap().is_none());
        let err = client.receive_frame(&mut cursor);
        assert!(err.is_err());
        assert_eq!(client.fail_code(), Some(CloseCode::MessageTooBig));
    }

    #[test]
    fn ws_frame_size_limit_enforced_on_receive() {
        let mut config = WsConfig::new(Url::parse("ws://example.com/").unwrap());
        config.max_frame_size = 16;
        let mut client = WsClient::new(config);
        let err = feed(
            &mut client,
            &[data_frame(WsOpcode::Binary, true, false, &[0u8; 32])],
        );
        assert!(err.is_err());
        assert_eq!(client.fail_code(), Some(CloseCode::ProtocolError));
    }

    #[test]
    fn ws_fail_code_set_on_decode_error() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        let mut cursor = Cursor::new(vec![0x83, 0x00]); // reserved opcode
        assert!(client.receive_frame(&mut cursor).is_err());
        assert_eq!(client.fail_code(), Some(CloseCode::ProtocolError));
    }

    #[test]
    fn ws_send_text_and_binary() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        client.state = WsState::Open;
        let mut out = Vec::new();
        client.send_text("hello", &mut out).unwrap();
        client.send_binary(&[1, 2, 3], &mut out).unwrap();
        let frames = decode_all(&out);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].opcode, WsOpcode::Text);
        assert_eq!(frames[0].payload, b"hello");
        assert!(frames[0].masked, "client frames must be masked");
        assert_eq!(frames[1].opcode, WsOpcode::Binary);
        assert_eq!(frames[1].payload, vec![1, 2, 3]);
    }

    #[test]
    fn ws_send_rejects_invalid_utf8_text() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        client.state = WsState::Open;
        let mut out = Vec::new();
        assert!(client
            .send_message(WsOpcode::Text, &[0xFF], &mut out)
            .is_err());
        assert!(client.send_message(WsOpcode::Ping, b"x", &mut out).is_err());
    }

    #[test]
    fn ws_send_rejects_when_not_open() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        let mut out = Vec::new();
        assert!(client.send_text("hi", &mut out).is_err());
    }

    #[test]
    fn ws_send_fragments_large_messages() {
        let mut config = WsConfig::new(Url::parse("ws://example.com/").unwrap());
        config.max_frame_size = 4;
        let mut client = WsClient::new(config);
        client.state = WsState::Open;
        let mut out = Vec::new();
        client.send_text("hello world", &mut out).unwrap();
        let frames = decode_all(&out);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].opcode, WsOpcode::Text);
        assert!(!frames[0].fin);
        assert_eq!(frames[1].opcode, WsOpcode::Continuation);
        assert!(!frames[1].fin);
        assert_eq!(frames[2].opcode, WsOpcode::Continuation);
        assert!(frames[2].fin);
        let joined: Vec<u8> = frames.iter().flat_map(|f| f.payload.clone()).collect();
        assert_eq!(joined, b"hello world");
    }

    #[test]
    fn ws_send_close_only_once() {
        let mut client = WsClient::new(WsConfig::new(Url::parse("ws://example.com/").unwrap()));
        client.state = WsState::Open;
        let mut out = Vec::new();
        client.send_close(CloseCode::Normal, "", &mut out).unwrap();
        assert!(client.send_close(CloseCode::Normal, "", &mut out).is_err());
        assert_eq!(
            out.len(),
            WsFrame::new_close(CloseCode::Normal, "".into(), true)
                .encode()
                .len()
        );
    }

    // ------------------------------------------------------ extension parsing

    #[test]
    fn parse_permessage_deflate_absent() {
        assert!(parse_permessage_deflate("").is_none());
        assert!(parse_permessage_deflate("x-webkit-deflate-frame").is_none());
        assert!(parse_permessage_deflate("permessage-deflate-fork").is_none());
    }

    #[test]
    fn parse_permessage_deflate_bare() {
        let params = parse_permessage_deflate("permessage-deflate").unwrap();
        assert_eq!(params, PermessageDeflateParams::default());
    }

    #[test]
    fn parse_permessage_deflate_with_params() {
        let params = parse_permessage_deflate(
            "permessage-deflate; client_max_window_bits=10; server_no_context_takeover",
        )
        .unwrap();
        assert_eq!(params.client_max_window_bits, Some(10));
        assert!(params.server_no_context_takeover);
        assert!(!params.client_no_context_takeover);
        assert_eq!(params.server_max_window_bits, None);
    }

    #[test]
    fn parse_permessage_deflate_case_and_space_insensitive() {
        let params =
            parse_permessage_deflate("  PerMessage-Deflate ;  Client_No_Context_Takeover ")
                .unwrap();
        assert!(params.client_no_context_takeover);
    }

    #[test]
    fn parse_permessage_deflate_multiple_offers() {
        let params = parse_permessage_deflate(
            "x-webkit-deflate-frame, permessage-deflate; server_max_window_bits=12",
        )
        .unwrap();
        assert_eq!(params.server_max_window_bits, Some(12));
    }

    #[test]
    fn parse_permessage_deflate_ignores_unknown_params() {
        let params =
            parse_permessage_deflate("permessage-deflate; unknown_param=1; client_max_window_bits")
                .unwrap();
        // A bare `client_max_window_bits` carries no value (RFC 7692 §5.1).
        assert_eq!(params.client_max_window_bits, None);
    }

    // ------------------------------------------------------------- deflate

    #[test]
    fn deflate_codec_roundtrip() {
        let params = PermessageDeflateParams::default();
        let mut codec = PermessageDeflate::new(&params, DeflateRole::Client);
        let mut peer = PermessageDeflate::new(&params, DeflateRole::Server);
        let big = vec![0u8; 100_000];
        for msg in [b"".as_slice(), b"x", REPEAT.as_bytes(), big.as_slice()] {
            let compressed = codec.compress_message(msg).unwrap();
            assert_eq!(peer.decompress_message(&compressed).unwrap(), msg);
        }
    }

    #[test]
    fn deflate_codec_context_takeover_shrinks_second_message() {
        let params = PermessageDeflateParams::default();
        let mut codec = PermessageDeflate::new(&params, DeflateRole::Client);
        let msg = REPEAT.repeat(8).into_bytes();
        let first = codec.compress_message(&msg).unwrap();
        let second = codec.compress_message(&msg).unwrap();
        assert!(
            second.len() < first.len(),
            "context takeover should shrink the second message ({} vs {})",
            first.len(),
            second.len()
        );
        let mut peer = PermessageDeflate::new(&params, DeflateRole::Server);
        assert_eq!(peer.decompress_message(&first).unwrap(), msg);
        assert_eq!(peer.decompress_message(&second).unwrap(), msg);
    }

    #[test]
    fn deflate_codec_no_context_takeover_is_stateless() {
        let params = PermessageDeflateParams {
            client_no_context_takeover: true,
            ..Default::default()
        };
        let mut codec = PermessageDeflate::new(&params, DeflateRole::Client);
        let msg = REPEAT.repeat(8).into_bytes();
        let first = codec.compress_message(&msg).unwrap();
        let second = codec.compress_message(&msg).unwrap();
        assert_eq!(first.len(), second.len());
        let mut peer = PermessageDeflate::new(&params, DeflateRole::Server);
        assert_eq!(peer.decompress_message(&first).unwrap(), msg);
        assert_eq!(peer.decompress_message(&second).unwrap(), msg);
    }

    #[test]
    fn deflate_codec_server_no_context_takeover_resets_decompressor() {
        let params = PermessageDeflateParams {
            server_no_context_takeover: true,
            ..Default::default()
        };
        let mut peer = PermessageDeflate::new(&params, DeflateRole::Server);
        let mut codec = PermessageDeflate::new(&params, DeflateRole::Client);
        let msg = REPEAT.repeat(8).into_bytes();
        let first = peer.compress_message(&msg).unwrap();
        let second = peer.compress_message(&msg).unwrap();
        assert_eq!(first.len(), second.len(), "peer compressor must reset");
        assert_eq!(codec.decompress_message(&first).unwrap(), msg);
        assert_eq!(codec.decompress_message(&second).unwrap(), msg);
    }

    #[test]
    fn deflate_codec_handles_bfinal_stream() {
        let mut scratch = vec![0u8; 8192];
        let mut compressor = Compress::new(Compression::default(), false);
        let stream = deflate_all(
            &mut compressor,
            &mut scratch,
            b"final message",
            FlushCompress::Finish,
        )
        .unwrap();
        let mut codec =
            PermessageDeflate::new(&PermessageDeflateParams::default(), DeflateRole::Client);
        assert_eq!(codec.decompress_message(&stream).unwrap(), b"final message");
        // The codec must have reset itself, so a fresh stream still decodes.
        let mut compressor = Compress::new(Compression::default(), false);
        let stream = deflate_all(
            &mut compressor,
            &mut scratch,
            b"another message",
            FlushCompress::Finish,
        )
        .unwrap();
        assert_eq!(
            codec.decompress_message(&stream).unwrap(),
            b"another message"
        );
    }

    #[test]
    fn deflate_decodes_rfc7692_reference_vector() {
        // RFC 7692 §7.2.3.1: the text message "Hello" compressed with one
        // fixed-Huffman DEFLATE block yields the payload
        //   f2 48 cd c9 c9 07 00
        // (the trailing 00 00 00 ff ff of §7.2.1 step 2 having been reduced
        // to its header octet by step 3). This is the wire format real peers
        // send, so decoding it proves interoperability.
        let mut codec =
            PermessageDeflate::new(&PermessageDeflateParams::default(), DeflateRole::Client);
        let payload = [0xf2, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00];
        assert_eq!(codec.decompress_message(&payload).unwrap(), b"Hello");
    }

    #[test]
    fn deflate_roundtrip_matches_rfc7692_wire_format() {
        // Compress "Hello" the way the RFC does and confirm our own payload is
        // byte-identical to the reference vector (modulo block type: miniz may
        // pick a dynamic block, so only the framing invariant is asserted).
        let params = PermessageDeflateParams::default();
        let mut codec = PermessageDeflate::new(&params, DeflateRole::Client);
        let out = codec.compress_message(b"Hello").unwrap();
        assert!(!out.ends_with(&DEFLATE_EMPTY_BLOCK));
        // Feeding it back through a peer codec must reproduce the message.
        let mut peer = PermessageDeflate::new(&params, DeflateRole::Server);
        assert_eq!(peer.decompress_message(&out).unwrap(), b"Hello");
    }

    #[test]
    fn deflate_codec_rejects_garbage() {
        let mut codec =
            PermessageDeflate::new(&PermessageDeflateParams::default(), DeflateRole::Client);
        assert!(codec.decompress_message(&[0xFF, 0xFF, 0xFF, 0xFF]).is_err());
    }

    #[test]
    fn deflate_supports_window_bits() {
        let mut params = PermessageDeflateParams::default();
        assert!(PermessageDeflate::supports(&params, DeflateRole::Client));
        assert!(PermessageDeflate::supports(&params, DeflateRole::Server));
        params.client_max_window_bits = Some(15);
        assert!(PermessageDeflate::supports(&params, DeflateRole::Client));
        params.client_max_window_bits = Some(10);
        assert!(!PermessageDeflate::supports(&params, DeflateRole::Client));
        // A restricted *server* window does not constrain our compressor.
        params.client_max_window_bits = None;
        params.server_max_window_bits = Some(10);
        assert!(PermessageDeflate::supports(&params, DeflateRole::Client));
        assert!(!PermessageDeflate::supports(&params, DeflateRole::Server));
        params.server_max_window_bits = Some(15);
        assert!(PermessageDeflate::supports(&params, DeflateRole::Server));
        params.server_max_window_bits = Some(9);
        assert!(!PermessageDeflate::supports(&params, DeflateRole::Server));
    }

    #[test]
    fn deflate_message_strips_the_tail_marker() {
        // RFC 7692 §7.2.1 step 3: the four octets `00 00 ff ff` are removed
        // from the tail, so the payload ends on the octet holding the
        // `BTYPE=00` header bits. The receiver re-appends them (§7.2.2).
        let params = PermessageDeflateParams::default();
        let mut codec = PermessageDeflate::new(&params, DeflateRole::Client);
        for msg in [b"".as_slice(), b"x", REPEAT.as_bytes()] {
            let out = codec.compress_message(msg).unwrap();
            assert!(
                !out.ends_with(&DEFLATE_EMPTY_BLOCK),
                "tail marker must be stripped: {:02x?}",
                out
            );
            assert_eq!(
                out.last().copied().map(|b| b & 0b111),
                Some(0),
                "last octet must carry the BTYPE=00 header bits: {:02x?}",
                out
            );
        }
    }

    #[test]
    fn deflate_message_never_ends_with_the_marker() {
        // The invariant that makes stripping a peer's stray marker safe: a
        // conformant payload's last octet has its low three bits clear, so it
        // can never be 0xff and the payload can never end with `00 00 ff ff`.
        let params = PermessageDeflateParams::default();
        let mut codec = PermessageDeflate::new(&params, DeflateRole::Client);
        for len in [0usize, 1, 2, 3, 7, 64, 1000, 70_000] {
            let msg = vec![0x41u8; len];
            let out = codec.compress_message(&msg).unwrap();
            assert!(
                !out.ends_with(&DEFLATE_EMPTY_BLOCK),
                "len {len}: payload must not end with the marker: {:02x?}",
                out
            );
        }
    }

    #[test]
    fn deflate_codec_tolerates_extra_tail_marker_from_peer() {
        // A non-conformant peer that forgot §7.2.1 step 3 leaves the marker
        // on the wire. The decompressor strips it before appending its own, so
        // the stream stays in step for the following message.
        let params = PermessageDeflateParams::default();
        let mut codec = PermessageDeflate::new(&params, DeflateRole::Client);
        let mut peer = PermessageDeflate::new(&params, DeflateRole::Server);
        let msg = REPEAT.repeat(4).into_bytes();
        let mut first = peer.compress_message(&msg).unwrap();
        first.extend_from_slice(&DEFLATE_EMPTY_BLOCK);
        let second = peer.compress_message(&msg).unwrap();
        assert_eq!(codec.decompress_message(&first).unwrap(), msg);
        assert_eq!(codec.decompress_message(&second).unwrap(), msg);
    }

    #[test]
    fn ws_deflate_negotiated_roundtrip() {
        let mut client = negotiated_client("permessage-deflate", loopback_config());
        assert!(client.is_compressed());
        assert!(client.deflate_params().is_some());
        let mut out = Vec::new();
        client
            .send_text("compress me compress me", &mut out)
            .unwrap();
        let frame = WsFrame::decode(&mut Cursor::new(out)).unwrap();
        assert!(frame.rsv1, "a compressed message sets RSV1");
        let params = parse_permessage_deflate("permessage-deflate").unwrap();
        let mut server = PermessageDeflate::new(&params, DeflateRole::Server);
        assert_eq!(
            server.decompress_message(&frame.payload).unwrap(),
            b"compress me compress me"
        );
    }

    #[test]
    fn ws_deflate_fragmented_message_sets_rsv1_once() {
        let mut config = loopback_config();
        config.max_frame_size = 8;
        let mut client = negotiated_client("permessage-deflate", config);
        let msg = "abcdefgh".repeat(4);
        let mut out = Vec::new();
        client.send_text(&msg, &mut out).unwrap();
        let frames = decode_all(&out);
        assert!(frames.len() > 1, "expected fragmentation");
        assert!(frames[0].rsv1);
        assert!(
            frames[1..].iter().all(|f| !f.rsv1),
            "RSV1 rides on the first frame only"
        );
        let joined: Vec<u8> = frames.iter().flat_map(|f| f.payload.clone()).collect();
        let params = parse_permessage_deflate("permessage-deflate").unwrap();
        let mut server = PermessageDeflate::new(&params, DeflateRole::Server);
        assert_eq!(server.decompress_message(&joined).unwrap(), msg.as_bytes());
    }

    #[test]
    fn ws_deflate_server_decline_leaves_messages_uncompressed() {
        let mut client = negotiated_client("", loopback_config());
        assert!(!client.is_compressed());
        assert!(client.deflate_params().is_none());
        let mut out = Vec::new();
        client.send_text("plain", &mut out).unwrap();
        let frame = WsFrame::decode(&mut Cursor::new(out)).unwrap();
        assert!(!frame.rsv1);
        assert_eq!(frame.payload, b"plain");
    }

    #[test]
    fn ws_deflate_client_max_window_bits_declined() {
        // flate2 cannot shrink the compressor window, so RFC 7692 §7.1.2.1
        // requires declining the connection instead.
        let mut client = WsClient::new(loopback_config());
        let request = client.build_upgrade_request().unwrap();
        let key = extract_key(&request);
        let mut headers = Headers::new();
        headers.append("Upgrade", "websocket");
        headers.append("Connection", "Upgrade");
        headers.append("Sec-WebSocket-Accept", compute_ws_accept(&key));
        headers.append(
            "Sec-WebSocket-Extensions",
            "permessage-deflate; client_max_window_bits=10",
        );
        assert!(client.process_upgrade_response(101, &headers).is_err());
    }

    #[test]
    fn ws_deflate_bomb_blocked() {
        let mut config = loopback_config();
        config.max_message_size = 1024;
        let mut client = negotiated_client("permessage-deflate", config);
        // 1 MiB of zeros deflates far below the frame limit but explodes past
        // max_message_size.
        let params = parse_permessage_deflate("permessage-deflate").unwrap();
        let mut server = PermessageDeflate::new(&params, DeflateRole::Server);
        let bomb = server.compress_message(&vec![0u8; 1024 * 1024]).unwrap();
        assert!(bomb.len() < DEFAULT_MAX_FRAME_SIZE);
        let err = feed(
            &mut client,
            &[data_frame(WsOpcode::Binary, true, true, &bomb)],
        );
        assert!(err.is_err());
        assert_eq!(client.fail_code(), Some(CloseCode::MessageTooBig));
    }

    // ------------------------------------------------------------ loopback TCP

    struct Loopback {
        addr: std::net::SocketAddr,
        server_frames: mpsc::Receiver<Vec<WsFrame>>,
    }

    /// Spawn a raw-TCP WebSocket server on loopback: it completes the
    /// handshake, writes `pre_script`, reads `expect_frames` client frames and
    /// (optionally) echoes them back.
    fn spawn_ws_server(
        ext: Option<String>,
        pre_script: Vec<Vec<u8>>,
        expect_frames: usize,
        echo: bool,
    ) -> Loopback {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let head = read_head(&mut sock);
            let key = extract_key(&head);
            let mut response = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n",
                compute_ws_accept(&key)
            );
            if let Some(ext) = ext {
                response.push_str(&format!("Sec-WebSocket-Extensions: {ext}\r\n"));
            }
            response.push_str("\r\n");
            sock.write_all(response.as_bytes()).unwrap();
            for frame in &pre_script {
                sock.write_all(frame).unwrap();
            }
            sock.flush().unwrap();
            let mut seen = Vec::new();
            for _ in 0..expect_frames {
                match WsFrame::decode(&mut sock) {
                    Ok(frame) => seen.push(frame),
                    Err(_) => break,
                }
            }
            if echo {
                for frame in &seen {
                    // A server must not mask the frames it sends (RFC 6455
                    // §5.1); `decode` leaves `masked` set to whatever the
                    // client put on the wire.
                    let mut reply = frame.clone();
                    reply.masked = false;
                    reply.masking_key = [0u8; 4];
                    sock.write_all(&reply.encode()).unwrap();
                }
                sock.flush().unwrap();
            }
            let _ = tx.send(seen);
            thread::sleep(Duration::from_millis(250));
        });
        Loopback {
            addr,
            server_frames: rx,
        }
    }

    /// Connect a `WsClient` to `addr` and complete the upgrade handshake.
    fn ws_connect(
        addr: std::net::SocketAddr,
        config: WsConfig,
    ) -> Result<(WsClient, TcpStream), NetError> {
        let mut client = WsClient::new(config);
        let mut sock = TcpStream::connect(addr)?;
        sock.set_read_timeout(Some(Duration::from_secs(10)))?;
        let request = client.build_upgrade_request()?;
        sock.write_all(&request)?;
        sock.flush()?;
        let head = read_head(&mut sock);
        let (status, headers) = parse_head(&head);
        let code: u16 = status.split(' ').nth(1).unwrap().parse().unwrap();
        client.process_upgrade_response(code, &headers)?;
        Ok((client, sock))
    }

    #[test]
    fn ws_loopback_handshake_and_echo() {
        let server = spawn_ws_server(None, Vec::new(), 1, true);
        let (mut client, mut sock) = ws_connect(server.addr, loopback_config()).expect("handshake");
        client.send_text("hello loopback", &mut sock).unwrap();
        let echoed = client.receive_frame(&mut sock).unwrap().unwrap();
        assert_eq!(echoed.opcode, WsOpcode::Text);
        assert_eq!(echoed.payload, b"hello loopback");
        let seen = server.server_frames.recv().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].payload, b"hello loopback");
        assert!(seen[0].masked, "client frames must be masked on the wire");
    }

    #[test]
    fn ws_loopback_rejects_wrong_accept() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = read_head(&mut sock);
            sock.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: not-the-right-value\r\n\r\n",
            )
            .unwrap();
            thread::sleep(Duration::from_millis(150));
        });
        assert!(ws_connect(addr, loopback_config()).is_err());
    }

    #[test]
    fn ws_loopback_rejects_non_101() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = read_head(&mut sock);
            sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
            thread::sleep(Duration::from_millis(150));
        });
        assert!(ws_connect(addr, loopback_config()).is_err());
    }

    #[test]
    fn ws_loopback_ping_pong() {
        let ping = WsFrame::new_ping(b"are you there".to_vec(), false);
        let server = spawn_ws_server(None, vec![ping.encode()], 1, false);
        let (mut client, mut sock) = ws_connect(server.addr, loopback_config()).expect("handshake");
        let reply = client.receive_frame(&mut sock).unwrap().unwrap();
        assert_eq!(reply.opcode, WsOpcode::Pong);
        assert_eq!(reply.payload, b"are you there");
        client.send_frame(reply, &mut sock).unwrap();
        let seen = server.server_frames.recv().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].opcode, WsOpcode::Pong);
        assert_eq!(seen[0].payload, b"are you there");
    }

    #[test]
    fn ws_loopback_close_handshake() {
        let close = WsFrame::new_close(CloseCode::GoingAway, "server shutdown".into(), false);
        let server = spawn_ws_server(None, vec![close.encode()], 1, false);
        let (mut client, mut sock) = ws_connect(server.addr, loopback_config()).expect("handshake");
        let echo = client.receive_frame(&mut sock).unwrap().unwrap();
        assert_eq!(echo.opcode, WsOpcode::Close);
        assert_eq!(echo.payload, close.payload);
        assert_eq!(client.state(), WsState::Closed);
        assert_eq!(client.close_code(), Some(CloseCode::GoingAway));
        assert_eq!(client.close_reason(), "server shutdown");
        client.send_frame(echo, &mut sock).unwrap();
        let seen = server.server_frames.recv().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].payload, close.payload);
    }

    #[test]
    fn ws_loopback_deflate_roundtrip() {
        let server = spawn_ws_server(Some("permessage-deflate".into()), Vec::new(), 1, false);
        let (mut client, mut sock) = ws_connect(server.addr, loopback_config()).expect("handshake");
        assert!(client.is_compressed());
        client
            .send_text("deflate this message please", &mut sock)
            .unwrap();
        let seen = server.server_frames.recv().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].rsv1);
        let params = parse_permessage_deflate("permessage-deflate").unwrap();
        let mut server_codec = PermessageDeflate::new(&params, DeflateRole::Server);
        assert_eq!(
            server_codec.decompress_message(&seen[0].payload).unwrap(),
            b"deflate this message please"
        );
    }

    #[test]
    fn ws_loopback_deflate_context_takeover_two_messages() {
        let server = spawn_ws_server(Some("permessage-deflate".into()), Vec::new(), 2, false);
        let (mut client, mut sock) = ws_connect(server.addr, loopback_config()).expect("handshake");
        let msg = REPEAT.repeat(8);
        client.send_text(&msg, &mut sock).unwrap();
        client.send_text(&msg, &mut sock).unwrap();
        let seen = server.server_frames.recv().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(
            seen[1].payload.len() < seen[0].payload.len(),
            "context takeover should shrink the second message"
        );
        let params = parse_permessage_deflate("permessage-deflate").unwrap();
        let mut server_codec = PermessageDeflate::new(&params, DeflateRole::Server);
        assert_eq!(
            server_codec.decompress_message(&seen[0].payload).unwrap(),
            msg.as_bytes()
        );
        assert_eq!(
            server_codec.decompress_message(&seen[1].payload).unwrap(),
            msg.as_bytes()
        );
    }

    #[test]
    fn ws_loopback_fragmented_send() {
        let mut config = loopback_config();
        config.max_frame_size = 4;
        let server = spawn_ws_server(None, Vec::new(), 3, false);
        let (mut client, mut sock) = ws_connect(server.addr, config).expect("handshake");
        client.send_text("hello world", &mut sock).unwrap();
        let seen = server.server_frames.recv().unwrap();
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0].opcode, WsOpcode::Text);
        assert!(!seen[0].fin);
        assert_eq!(seen[1].opcode, WsOpcode::Continuation);
        assert!(!seen[1].fin);
        assert_eq!(seen[2].opcode, WsOpcode::Continuation);
        assert!(seen[2].fin);
        let joined: Vec<u8> = seen.iter().flat_map(|f| f.payload.clone()).collect();
        assert_eq!(joined, b"hello world");
    }
}
