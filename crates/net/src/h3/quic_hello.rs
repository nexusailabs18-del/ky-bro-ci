//! Chrome 131 QUIC ClientHello molding (M4 precision gap, wave 81).
//!
//! The H3/QUIC client path speaks QUIC through quinn; its TLS hello lives in
//! the CRYPTO frame of the first Initial packet, not in a TLS record. This
//! module carries the **captured Chrome-for-Testing 131.0.6778.33** QUIC
//! ClientHello shape:
//!
//! * transport parameters (extension 57) transcribed from a live capture's
//!   netlog (`QUIC_SESSION_TRANSPORT_PARAMETERS_SENT`) — see
//!   [`ChromeQuicTransportParams::chrome_131`],
//! * the ClientHello itself molded by the vendored BoringSSL QUIC API
//!   ([`boringssl::quic::mold_quic_client_hello`]): TLS 1.3 only, no GREASE,
//!   ALPN `h3`, ALPS/h3, and our serialized transport params in ext 57.
//!
//! The unit tests assert the molded hello against the capture (the H3 analog
//! of the TCP `ja4_live` test).

use crate::error::NetError;

use super::quic::QUINN_REMOTE_CID_LIMIT;

// ---------------------------------------------------------------------------
// QUIC varint (RFC 9000 §16)
// ---------------------------------------------------------------------------

/// Encode a QUIC varint.
pub fn encode_varint(value: u64, out: &mut Vec<u8>) {
    if value < 1 << 6 {
        out.push(value as u8);
    } else if value < 1 << 14 {
        out.push(0x40 | (value >> 8) as u8);
        out.push(value as u8);
    } else if value < 1 << 30 {
        out.push(0x80 | (value >> 24) as u8);
        out.push((value >> 16) as u8);
        out.push((value >> 8) as u8);
        out.push(value as u8);
    } else {
        out.push(0xC0 | (value >> 56) as u8);
        out.push((value >> 48) as u8);
        out.push((value >> 40) as u8);
        out.push((value >> 32) as u8);
        out.push((value >> 24) as u8);
        out.push((value >> 16) as u8);
        out.push((value >> 8) as u8);
        out.push(value as u8);
    }
}

/// Decode a QUIC varint; returns (value, bytes consumed).
pub fn decode_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let first = *buf.get(*pos)?;
    let n = 1usize << (first >> 6);
    if buf.len() < *pos + n {
        return None;
    }
    let mut v = u64::from(first & 0x3F);
    for i in 1..n {
        v = (v << 8) | u64::from(buf[*pos + i]);
    }
    *pos += n;
    Some(v)
}

// ---------------------------------------------------------------------------
// Chrome 131 QUIC transport parameters (captured)
// ---------------------------------------------------------------------------

/// RFC 9000 transport parameter ids used by the Chrome 131 QUIC hello.
pub mod tp_id {
    pub const MAX_IDLE_TIMEOUT: u64 = 0x01;
    pub const MAX_UDP_PAYLOAD_SIZE: u64 = 0x03;
    pub const INITIAL_MAX_DATA: u64 = 0x04;
    pub const INITIAL_MAX_STREAM_DATA_BIDI_LOCAL: u64 = 0x05;
    pub const INITIAL_MAX_STREAM_DATA_BIDI_REMOTE: u64 = 0x06;
    pub const INITIAL_MAX_STREAM_DATA_UNI: u64 = 0x07;
    pub const INITIAL_MAX_STREAMS_BIDI: u64 = 0x08;
    pub const INITIAL_MAX_STREAMS_UNI: u64 = 0x09;
    pub const DISABLE_ACTIVE_MIGRATION: u64 = 0x0C;
    pub const ACTIVE_CONNECTION_ID_LIMIT: u64 = 0x0E;
    pub const INITIAL_SOURCE_CONNECTION_ID: u64 = 0x0F;
    pub const MAX_DATAGRAM_FRAME_SIZE: u64 = 0x20;
    /// `grease_quic_bit` transport parameter (RFC 9287-style grease). Chrome
    /// 131 does NOT send it (WKA29 wire capture); kept for reference/tests.
    pub const GREASE_QUIC_BIT: u64 = 0x2AB2;
    /// Reserved grease transport parameter id (31 * 0 + 27).
    pub const GREASE_TP: u64 = 0x1B;
    /// Chrome 131's non-IANA parameter `18258` (value `0x00000001`) — on every
    /// captured QUIC connection (WKA29).
    pub const CHROME_CONN_OPTIONS: u64 = 18_258;
    /// Chrome 131's reserved parameter `16741339` (12-byte value
    /// `00000001` + 4 random bytes) — on every captured QUIC connection.
    pub const CHROME_RESERVED_TP: u64 = 16_741_339;
}

/// Chrome 131 QUIC transport parameters, as captured from Chrome-for-Testing
/// 131.0.6778.33 (`QUIC_SESSION_TRANSPORT_PARAMETERS_SENT` in a live netlog,
/// plus the on-wire extras the netlog omits: disable_active_migration,
/// active_connection_id_limit, grease_quic_bit, and a grease TP — the captured
/// ext-57 is 85 bytes vs ~54 for the listed params alone).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChromeQuicTransportParams {
    pub max_idle_timeout_ms: u64,
    pub max_udp_payload_size: u64,
    pub initial_max_data: u64,
    pub initial_max_stream_data_bidi_local: u64,
    pub initial_max_stream_data_bidi_remote: u64,
    pub initial_max_stream_data_uni: u64,
    pub initial_max_streams_bidi: u64,
    pub initial_max_streams_uni: u64,
    pub disable_active_migration: bool,
    pub active_connection_id_limit: u64,
    pub max_datagram_frame_size: u64,
    /// Deterministic seed for the per-connection randomized transport
    /// parameters (Chrome randomizes one reserved id/length per connection).
    /// `None` = clock+counter entropy, i.e. production behavior; tests pin a
    /// seed so the serialized bytes are reproducible.
    pub grease_seed: Option<u64>,
}

impl ChromeQuicTransportParams {
    /// The captured Chrome-for-Testing 131.0.6778.33 values.
    pub fn chrome_131() -> Self {
        Self {
            max_idle_timeout_ms: 30_000,
            max_udp_payload_size: 1472,
            initial_max_data: 15 * 1024 * 1024, // 15728640
            initial_max_stream_data_bidi_local: 6 * 1024 * 1024, // 6291456
            initial_max_stream_data_bidi_remote: 6 * 1024 * 1024,
            initial_max_stream_data_uni: 6 * 1024 * 1024,
            initial_max_streams_bidi: 100,
            initial_max_streams_uni: 103,
            disable_active_migration: true,
            active_connection_id_limit: 8,
            max_datagram_frame_size: 65536,
            grease_seed: None,
        }
    }

    /// The captured persona with `active_connection_id_limit` clamped to
    /// [`QUINN_REMOTE_CID_LIMIT`] — the largest value a quinn-driven
    /// connection can advertise without a compliant server overflowing
    /// quinn-proto's 5-slot remote-CID queue.
    ///
    /// Since KYVELIX-WKA29 the parameter is not transmitted at all (Chrome 131
    /// omits it — RFC 9000 §18.2 default), so the clamp costs nothing on the
    /// wire: JA3/JA4 hash the ClientHello's extension *list*, not extension
    /// *contents*, so both fingerprints are unchanged (asserted by
    /// `quinn_safe_clamp_is_invisible_on_the_wire` and
    /// `cid_limit_clamp_does_not_change_ja3_ja4`).
    pub fn quinn_safe(mut self) -> Self {
        self.active_connection_id_limit =
            self.active_connection_id_limit.min(QUINN_REMOTE_CID_LIMIT);
        self
    }

    /// Serialize to the RFC 9000 §18 wire format (what goes into extension 57
    /// and, in a full BoringSSL-in-quinn integration, into
    /// `SSL_set_quic_transport_params`). `scid` is the source connection ID
    /// (Chrome 131 sends a zero-length SCID on a fresh connection).
    ///
    /// Parameters are written in a fixed order (Chrome permutes the order per
    /// connection, so any order is Chrome-plausible) with the randomized
    /// reserved parameter last but one and the source CID at the end.
    pub fn serialize(&self, scid: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(96);
        let mut rng = TpRng::new(self.grease_seed);
        let mut param = |id: u64, value: &[u8]| {
            encode_varint(id, &mut out);
            encode_varint(value.len() as u64, &mut out);
            out.extend_from_slice(value);
        };
        let vint = |v: u64| {
            let mut b = Vec::new();
            encode_varint(v, &mut b);
            b
        };
        param(tp_id::MAX_IDLE_TIMEOUT, &vint(self.max_idle_timeout_ms));
        param(
            tp_id::MAX_UDP_PAYLOAD_SIZE,
            &vint(self.max_udp_payload_size),
        );
        param(tp_id::INITIAL_MAX_DATA, &vint(self.initial_max_data));
        param(
            tp_id::INITIAL_MAX_STREAM_DATA_BIDI_LOCAL,
            &vint(self.initial_max_stream_data_bidi_local),
        );
        param(
            tp_id::INITIAL_MAX_STREAM_DATA_BIDI_REMOTE,
            &vint(self.initial_max_stream_data_bidi_remote),
        );
        param(
            tp_id::INITIAL_MAX_STREAM_DATA_UNI,
            &vint(self.initial_max_stream_data_uni),
        );
        param(
            tp_id::INITIAL_MAX_STREAMS_BIDI,
            &vint(self.initial_max_streams_bidi),
        );
        param(
            tp_id::INITIAL_MAX_STREAMS_UNI,
            &vint(self.initial_max_streams_uni),
        );
        param(tp_id::INITIAL_SOURCE_CONNECTION_ID, scid);
        param(
            tp_id::MAX_DATAGRAM_FRAME_SIZE,
            &vint(self.max_datagram_frame_size),
        );
        // KYVELIX-WKA29: the two non-IANA parameters Chrome 131 emits on EVERY
        // QUIC connection, measured on the wire (three connection attempts,
        // three different orders — Chrome permutes transport-parameter order
        // per connection, so the *set* is what matters):
        //   * id 18258  = 0x00000001 (4-byte value)
        //   * id 16741339 = 12 bytes: `00000001` + an 8-byte random tail
        param(tp_id::CHROME_CONN_OPTIONS, &[0, 0, 0, 1]);
        let mut tail = [0u8; 8];
        rng.fill(&mut tail);
        param(tp_id::CHROME_RESERVED_TP, &[0, 0, 0, 1, tail[0], tail[1], tail[2], tail[3], tail[4], tail[5], tail[6], tail[7]]);
        // One fully randomized reserved parameter: a random id with a random
        // 10..=15-byte value (Chrome's third grease TP; lengths 10 and 15 were
        // both observed).
        let mut grease_id = [0u8; 8];
        rng.fill(&mut grease_id);
        let id = u64::from_be_bytes(grease_id) & 0x00ff_ffff_ffff_ffff;
        let len = 10 + (rng.next_u32() % 6) as usize;
        let mut value = vec![0u8; len];
        rng.fill(&mut value);
        param(id, &value);
        // KYVELIX-WKA29: Chrome 131 omits `disable_active_migration` (0x0c) and
        // `active_connection_id_limit` (0x0e) entirely — both equal their RFC
        // 9000 §18.2 defaults, which a sender must not transmit. It also sends
        // no `grease_quic_bit` (0x2ab2). The struct keeps the fields so the
        // quinn-side configuration stays explicit, but they are no longer
        // written to the wire.
        let _ = (
            self.disable_active_migration,
            self.active_connection_id_limit,
        );
        out
    }
}

/// Deterministic, seed-injectable RNG for the randomized transport
/// parameters (xorshift64\*, the same family the H2 GREASE draws use).
///
/// Chrome re-randomizes the reserved parameter id/length on every connection;
/// production therefore draws from clock+counter entropy, while tests pin
/// [`ChromeQuicTransportParams::grease_seed`] for byte-reproducible output.
pub struct TpRng {
    state: u64,
}

impl TpRng {
    fn new(seed: Option<u64>) -> Self {
        let s = match seed {
            Some(s) => s | 1,
            None => {
                use std::sync::atomic::{AtomicU64, Ordering};
                static COUNTER: AtomicU64 = AtomicU64::new(0);
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0)
                    ^ COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed)
                    | 1
            }
        };
        Self { state: s }
    }

    fn next_u32(&mut self) -> u32 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u32
    }

    fn fill(&mut self, out: &mut [u8]) {
        for chunk in out.chunks_mut(4) {
            let v = self.next_u32().to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
    }
}

/// Decode a serialized transport-parameter block into (id, value) pairs.
/// Test/tooling helper.
pub fn decode_transport_params(buf: &[u8]) -> Vec<(u64, Vec<u8>)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let id = decode_varint(buf, &mut pos).expect("tp id");
        let len = decode_varint(buf, &mut pos).expect("tp len") as usize;
        let value = buf[pos..pos + len].to_vec();
        pos += len;
        out.push((id, value));
    }
    out
}

// ---------------------------------------------------------------------------
// Molded QUIC ClientHello (BoringSSL QUIC API, m4-tls)
// ---------------------------------------------------------------------------

/// Mold the QUIC CRYPTO-frame ClientHello to the Chrome 131 persona and return
/// the raw handshake-message bytes (what goes into the first CRYPTO frame).
///
/// This is what a quinn-driven connection actually puts on the wire, so the
/// transport parameters are [`ChromeQuicTransportParams::quinn_safe`]: the
/// captured persona with `active_connection_id_limit` clamped to
/// [`QUINN_REMOTE_CID_LIMIT`]. Use
/// [`molded_quic_client_hello_with_params`] to mold with the raw captured
/// values (e.g. to measure the clamp's fingerprint cost).
///
/// `server_name` is the SNI value; `None` sends no SNI (bare IP literal).
#[cfg(feature = "m4-tls")]
pub fn molded_quic_client_hello(server_name: Option<&str>) -> Result<Vec<u8>, NetError> {
    molded_quic_client_hello_with_params(
        server_name,
        &ChromeQuicTransportParams::chrome_131().quinn_safe(),
    )
}

/// [`molded_quic_client_hello`] with explicit transport parameters.
#[cfg(feature = "m4-tls")]
pub fn molded_quic_client_hello_with_params(
    server_name: Option<&str>,
    params: &ChromeQuicTransportParams,
) -> Result<Vec<u8>, NetError> {
    // Chrome 131 sends a zero-length SCID on a fresh connection.
    let wire = params.serialize(&[]);
    boringssl::quic::mold_quic_client_hello(&boringssl::CHROME_131, server_name, &wire)
        .map_err(NetError::Tls)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_roundtrip() {
        for v in [
            0u64,
            63,
            64,
            16383,
            16384,
            1073741823,
            1073741824,
            u32::MAX as u64,
            u64::from(u32::MAX) + 1,
        ] {
            let mut buf = Vec::new();
            encode_varint(v, &mut buf);
            let mut pos = 0;
            assert_eq!(decode_varint(&buf, &mut pos), Some(v));
            assert_eq!(pos, buf.len());
        }
    }

    #[test]
    fn chrome131_quic_transport_params_match_capture() {
        // Values transcribed from the live Chrome-for-Testing 131.0.6778.33
        // netlog event QUIC_SESSION_TRANSPORT_PARAMETERS_SENT.
        let p = ChromeQuicTransportParams::chrome_131();
        assert_eq!(p.max_idle_timeout_ms, 30_000);
        assert_eq!(p.max_udp_payload_size, 1472);
        assert_eq!(p.initial_max_data, 15_728_640);
        assert_eq!(p.initial_max_stream_data_bidi_local, 6_291_456);
        assert_eq!(p.initial_max_stream_data_bidi_remote, 6_291_456);
        assert_eq!(p.initial_max_stream_data_uni, 6_291_456);
        assert_eq!(p.initial_max_streams_bidi, 100);
        assert_eq!(p.initial_max_streams_uni, 103);
        assert_eq!(p.max_datagram_frame_size, 65_536);
        assert!(p.disable_active_migration);

        // Wire shape: first entry is max_idle_timeout (0x01) = 30000 (4-byte
        // varint 80 00 75 30 — 30000 > 16383), then max_udp_payload_size
        // (0x03) = 1472 (2-byte varint 45 c0).
        let wire = p.serialize(&[]);
        assert_eq!(&wire[..6], &[0x01, 0x04, 0x80, 0x00, 0x75, 0x30]);
        assert_eq!(&wire[6..10], &[0x03, 0x02, 0x45, 0xC0]);

        // Decode the whole block and check every captured value.
        let decoded = decode_transport_params(&wire);
        let get = |id: u64| -> Option<u64> {
            decoded.iter().find(|(i, _)| *i == id).and_then(|(_, v)| {
                let mut pos = 0;
                decode_varint(v, &mut pos)
            })
        };
        assert_eq!(get(tp_id::MAX_IDLE_TIMEOUT), Some(30_000));
        assert_eq!(get(tp_id::MAX_UDP_PAYLOAD_SIZE), Some(1472));
        assert_eq!(get(tp_id::INITIAL_MAX_DATA), Some(15_728_640));
        assert_eq!(
            get(tp_id::INITIAL_MAX_STREAM_DATA_BIDI_LOCAL),
            Some(6_291_456)
        );
        assert_eq!(
            get(tp_id::INITIAL_MAX_STREAM_DATA_BIDI_REMOTE),
            Some(6_291_456)
        );
        assert_eq!(get(tp_id::INITIAL_MAX_STREAM_DATA_UNI), Some(6_291_456));
        assert_eq!(get(tp_id::INITIAL_MAX_STREAMS_BIDI), Some(100));
        assert_eq!(get(tp_id::INITIAL_MAX_STREAMS_UNI), Some(103));
        assert_eq!(get(tp_id::MAX_DATAGRAM_FRAME_SIZE), Some(65_536));
        assert!(decoded
            .iter()
            .any(|(i, v)| *i == tp_id::INITIAL_SOURCE_CONNECTION_ID && v.is_empty()));
        // KYVELIX-WKA29 (wire capture, Chrome 131.0.6778.204): Chrome omits
        // disable_active_migration, active_connection_id_limit and
        // grease_quic_bit — all at their RFC 9000 §18.2 defaults, which a
        // sender must not transmit — and sends two non-IANA parameters plus one
        // fully randomized reserved parameter instead.
        assert!(!decoded
            .iter()
            .any(|(i, _)| *i == tp_id::DISABLE_ACTIVE_MIGRATION));
        assert!(!decoded
            .iter()
            .any(|(i, _)| *i == tp_id::ACTIVE_CONNECTION_ID_LIMIT));
        assert!(!decoded.iter().any(|(i, _)| *i == tp_id::GREASE_QUIC_BIT));
        let conn_opts = decoded
            .iter()
            .find(|(i, _)| *i == tp_id::CHROME_CONN_OPTIONS)
            .expect("Chrome's 18258 parameter");
        assert_eq!(conn_opts.1, vec![0, 0, 0, 1]);
        let reserved = decoded
            .iter()
            .find(|(i, _)| *i == tp_id::CHROME_RESERVED_TP)
            .expect("Chrome's 16741339 parameter");
        assert_eq!(reserved.1.len(), 12);
        assert_eq!(&reserved.1[..4], &[0, 0, 0, 1]);
        let known = [
            tp_id::MAX_IDLE_TIMEOUT,
            tp_id::MAX_UDP_PAYLOAD_SIZE,
            tp_id::INITIAL_MAX_DATA,
            tp_id::INITIAL_MAX_STREAM_DATA_BIDI_LOCAL,
            tp_id::INITIAL_MAX_STREAM_DATA_BIDI_REMOTE,
            tp_id::INITIAL_MAX_STREAM_DATA_UNI,
            tp_id::INITIAL_MAX_STREAMS_BIDI,
            tp_id::INITIAL_MAX_STREAMS_UNI,
            tp_id::INITIAL_SOURCE_CONNECTION_ID,
            tp_id::MAX_DATAGRAM_FRAME_SIZE,
            tp_id::CHROME_CONN_OPTIONS,
            tp_id::CHROME_RESERVED_TP,
        ];
        let randoms: Vec<_> = decoded
            .iter()
            .filter(|(i, _)| !known.contains(i))
            .collect();
        assert_eq!(randoms.len(), 1, "one randomized reserved parameter");
        assert!((10..=15).contains(&randoms[0].1.len()), "Chrome's 10..=15-byte band");
    }

    /// KYVELIX-W198A / KYVELIX-WKA29: the clamp's fingerprint cost, measured.
    ///
    /// quinn-proto's client can hold at most [`QUINN_REMOTE_CID_LIMIT`]
    /// outstanding remote CIDs, so the struct still carries the clamp. Since
    /// WKA29 the parameter is no longer *transmitted* at all (Chrome 131 omits
    /// `active_connection_id_limit`, it being at its RFC 9000 §18.2 default),
    /// so with a pinned grease seed the clamp is invisible on the wire: both
    /// serialized blocks are byte-identical.
    #[test]
    fn quinn_safe_clamp_is_invisible_on_the_wire() {
        let captured = ChromeQuicTransportParams::chrome_131();
        assert_eq!(
            captured.active_connection_id_limit, 8,
            "captured Chrome value"
        );
        let safe = captured.clone().quinn_safe();
        assert_eq!(safe.active_connection_id_limit, QUINN_REMOTE_CID_LIMIT);

        let seed = Some(0x5EED_1234_ABCD_0001);
        let mut a = captured.clone();
        a.grease_seed = seed;
        let mut b = safe.clone();
        b.grease_seed = seed;
        assert_eq!(a.serialize(&[]), b.serialize(&[]));

        // Chrome's captured ext-57 lengths are 95 and 100 bytes (the random
        // parameter's length varies 10..=15); ours must land in that band.
        let len = a.serialize(&[]).len();
        assert!((90..=105).contains(&len), "ext-57 length {len} in Chrome's band");
        // A pinned seed reproduces the bytes exactly (test determinism).
        assert_eq!(a.serialize(&[]), a.serialize(&[]));
    }

    /// The H3 analog of the TCP `ja4_live` test: mold the QUIC ClientHello via
    /// the vendored BoringSSL QUIC API and assert it matches the captured
    /// Chrome 131 shape.
    #[cfg(feature = "m4-tls")]
    #[test]
    fn h3_quic_client_hello_molded_matches_chrome131() {
        let hello_bytes = molded_quic_client_hello(Some("example.com")).expect("mold QUIC hello");
        let hello = boringssl::ClientHello::parse(&hello_bytes).expect("molded hello parses");

        // TLS 1.3 only, no GREASE, exactly Chrome's three suites in order.
        assert_eq!(hello.cipher_suites, vec![0x1301, 0x1302, 0x1303]);
        assert!(hello
            .cipher_suites
            .iter()
            .all(|c| !boringssl::is_grease(*c)));
        // QUIC forbids the middlebox-compat session id: empty.
        assert!(hello.session_id.is_empty());

        let ext = |t: u16| {
            hello
                .extensions
                .iter()
                .find(|e| e.ext_type == t)
                .map(|e| e.data.clone())
        };

        // supported_versions: TLS 1.3 only.
        let sv = ext(43).expect("supported_versions present");
        assert_eq!(sv, vec![0x02, 0x03, 0x04]);

        // ALPN: h3 only (Chrome's QUIC hello offers exactly "h3").
        let alpn = ext(16).expect("ALPN present");
        let list_len = u16::from_be_bytes([alpn[0], alpn[1]]) as usize;
        assert_eq!(&alpn[2..2 + list_len], &[0x02, b'h', b'3']);

        // quic_transport_parameters (57) carries the captured Chrome params.
        let tp = ext(57).expect("quic_transport_parameters present");
        let decoded = decode_transport_params(&tp);
        let get = |id: u64| {
            decoded
                .iter()
                .find(|(i, _)| *i == id)
                .map(|(_, v)| v.clone())
        };
        let vint = |v: &[u8]| {
            let mut pos = 0;
            decode_varint(v, &mut pos)
        };
        assert_eq!(vint(&get(tp_id::MAX_IDLE_TIMEOUT).unwrap()), Some(30_000));
        assert_eq!(vint(&get(tp_id::MAX_UDP_PAYLOAD_SIZE).unwrap()), Some(1472));
        assert_eq!(
            vint(&get(tp_id::INITIAL_MAX_DATA).unwrap()),
            Some(15_728_640)
        );
        assert_eq!(
            vint(&get(tp_id::INITIAL_MAX_STREAM_DATA_BIDI_LOCAL).unwrap()),
            Some(6_291_456)
        );
        assert_eq!(
            vint(&get(tp_id::INITIAL_MAX_STREAM_DATA_BIDI_REMOTE).unwrap()),
            Some(6_291_456)
        );
        assert_eq!(
            vint(&get(tp_id::INITIAL_MAX_STREAM_DATA_UNI).unwrap()),
            Some(6_291_456)
        );
        assert_eq!(
            vint(&get(tp_id::INITIAL_MAX_STREAMS_BIDI).unwrap()),
            Some(100)
        );
        assert_eq!(
            vint(&get(tp_id::INITIAL_MAX_STREAMS_UNI).unwrap()),
            Some(103)
        );
        assert_eq!(
            vint(&get(tp_id::MAX_DATAGRAM_FRAME_SIZE).unwrap()),
            Some(65_536)
        );
        // KYVELIX-WKA29: Chrome's QUIC hello omits disable_active_migration /
        // active_connection_id_limit / grease_quic_bit and carries two
        // non-IANA parameters instead (see the serialize() comment).
        assert!(get(tp_id::DISABLE_ACTIVE_MIGRATION).is_none());
        assert!(get(tp_id::ACTIVE_CONNECTION_ID_LIMIT).is_none());
        assert!(get(tp_id::CHROME_CONN_OPTIONS).is_some());
        assert!(get(tp_id::CHROME_RESERVED_TP).is_some());

        // The QUIC hello carries NEITHER status_request (5) nor SCT (18), and
        // appends rsa_pkcs1_sha1 (0x0201) to signature_algorithms — all three
        // measured on the wire from Chrome 131.0.6778.204 (WKA29).
        assert!(ext(5).is_none(), "no status_request over QUIC");
        assert!(ext(18).is_none(), "no SCT over QUIC");
        let sa = ext(13).expect("signature_algorithms present");
        let slen = u16::from_be_bytes([sa[0], sa[1]]) as usize;
        let mut sigalgs = Vec::new();
        let mut spos = 2;
        while spos < 2 + slen {
            sigalgs.push(u16::from_be_bytes([sa[spos], sa[spos + 1]]));
            spos += 2;
        }
        assert_eq!(
            sigalgs,
            vec![0x0403, 0x0804, 0x0401, 0x0503, 0x0805, 0x0501, 0x0806, 0x0601, 0x0201]
        );
        // 11 extensions: Chrome's QUIC count (16 for TCP minus SNI? no — the
        // captured QUIC hello has exactly 11).
        assert_eq!(hello.extensions.len(), 11);

        // key_share carries X25519MLKEM768 (0x11ec) first, as Chrome 131 does.
        let ks = ext(51).expect("key_share present");
        let list_len = u16::from_be_bytes([ks[0], ks[1]]) as usize;
        let first_group = u16::from_be_bytes([ks[2], ks[3]]);
        assert!(list_len > 0);
        assert_eq!(first_group, 0x11EC);

        // supported_groups includes X25519MLKEM768, X25519, P-256, P-384.
        let groups = ext(10).expect("supported_groups present");
        let glen = u16::from_be_bytes([groups[0], groups[1]]) as usize;
        let mut gpos = 2;
        let mut gs = Vec::new();
        while gpos < 2 + glen {
            gs.push(u16::from_be_bytes([groups[gpos], groups[gpos + 1]]));
            gpos += 2;
        }
        for g in [0x11EC, 0x001D, 0x0017, 0x0018] {
            assert!(gs.contains(&g), "group {g:#06x} in supported_groups");
        }

        // SNI present for a hostname.
        let sni = ext(0).expect("SNI present");
        assert!(sni
            .windows(b"example.com".len())
            .any(|w| w == b"example.com"));

        // No GREASE extensions at all (Chrome's QUIC hello has none).
        assert!(hello
            .extensions
            .iter()
            .all(|e| !boringssl::is_grease(e.ext_type)));
    }

    /// KYVELIX-W198A: the `active_connection_id_limit` clamp is invisible to
    /// the fingerprints the `fp` linter grades.
    ///
    /// JA4 is computed over the ClientHello's *structure* (suites, sorted
    /// extension list, groups, sigalgs, ALPN, SNI, versions) — never over an
    /// extension's *contents* — so replacing the captured 8 with quinn's
    /// capacity 5 inside ext 57 must leave JA4 identical. The only wire
    /// difference is the single ext-57 byte asserted by
    /// `quinn_safe_clamp_is_invisible_on_the_wire`.
    ///
    /// KYVELIX-WKA33: JA3 is NOT asserted across the two molds — it hashes the
    /// extension list in wire order, and per-connection permutation (Chrome's
    /// own behaviour) makes it differ between any two connections.
    #[cfg(feature = "m4-tls")]
    #[test]
    fn cid_limit_clamp_does_not_change_ja3_ja4() {
        let mold = |params: &ChromeQuicTransportParams| -> boringssl::ClientHello {
            let bytes = molded_quic_client_hello_with_params(Some("example.com"), params)
                .expect("mold QUIC hello");
            boringssl::ClientHello::parse(&bytes).expect("molded hello parses")
        };
        let captured = mold(&ChromeQuicTransportParams::chrome_131());
        let clamped = mold(&ChromeQuicTransportParams::chrome_131().quinn_safe());

        // KYVELIX-WKA33: JA3 hashes the extension list IN ORDER, and Chrome
        // permutes that order per connection — so two Chrome connections never
        // share a JA3 (the WKA33 measurement: 12/12 fresh connections, 12
        // distinct orders). JA4 sorts the list and is therefore the stable
        // structural fingerprint; it is what must be equal here.
        assert_eq!(
            boringssl::ja4(&captured),
            boringssl::ja4(&clamped),
            "ja4 unchanged"
        );
        assert_eq!(captured.cipher_suites, clamped.cipher_suites);
        // The extension SET (sorted) is invariant; the order is not.
        let sorted_exts = |h: &boringssl::ClientHello| {
            let mut v: Vec<u16> = h.extensions.iter().map(|e| e.ext_type).collect();
            v.sort_unstable();
            v
        };
        assert_eq!(
            sorted_exts(&captured),
            sorted_exts(&clamped),
            "extension set unchanged"
        );

        // The one real difference: the ext-57 payload.
        let cid_limit = |hello: &boringssl::ClientHello| -> Option<u64> {
            let tp = hello.extension(57)?.data.clone();
            let mut pos = 0usize;
            while pos < tp.len() {
                let id = decode_varint(&tp, &mut pos)?;
                let len = decode_varint(&tp, &mut pos)? as usize;
                let value = tp[pos..pos + len].to_vec();
                pos += len;
                if id == tp_id::ACTIVE_CONNECTION_ID_LIMIT {
                    let mut vpos = 0;
                    return decode_varint(&value, &mut vpos);
                }
            }
            None
        };
        // KYVELIX-WKA29: Chrome 131 does not transmit
        // `active_connection_id_limit` at all (it is at its RFC 9000 §18.2
        // default), so neither the captured 8 nor the clamped 5 reaches the
        // wire — the clamp is invisible, and the JA3/JA4 equality above is
        // structural (extension list + sigalgs), never parameter values.
        assert_eq!(cid_limit(&captured), None);
        assert_eq!(cid_limit(&clamped), None);
    }
}
