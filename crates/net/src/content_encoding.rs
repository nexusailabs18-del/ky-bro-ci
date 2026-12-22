//! KYVELIX-W175A: `Content-Encoding` response decoding + `Accept-Encoding`
//! negotiation (RFC 9110 §8.4, RFC 1952 gzip, RFC 1950/1951 deflate,
//! RFC 7932 brotli, RFC 8878 zstd).
//!
//! Before this module the engine forwarded whatever bytes the origin sent:
//! a `Content-Encoding: gzip` response reached the page as raw DEFLATE
//! garbage, and the 13 WPT content-encoding cases failed. Chrome negotiates
//! `Accept-Encoding: gzip, deflate, br, zstd` on every ordinary request and
//! transparently decodes the response body, so the engine now does the same.
//!
//! KYVELIX-W247A adds the two dictionary codings of the Compression Dictionary
//! Transport (draft-ietf-httpbis-compression-dictionary): `dcb`
//! (brotli-with-dictionary) and `dcz` (zstd-with-dictionary). They carry the
//! SHA-256 of the dictionary they were compressed against in their framing, so
//! decoding one is a hash lookup into [`crate::dictionary::DictionaryStore`]
//! followed by an ordinary inflate with that dictionary attached — see
//! [`decode_with_dictionary`].
//!
//! # What lives here
//!
//! * [`ACCEPT_ENCODING`] — the exact value Chrome 131 puts on the wire
//!   (verified against `tests/fixtures/request-will-be-sent/wire-order.json`
//!   and the h2 golden in `tests/h2_fingerprint_golden.rs`, which pins
//!   `accept-encoding: gzip, deflate, br, zstd` at Chrome's wire position —
//!   after `sec-fetch-dest`, before the RFC 9218 `priority` header).
//! * [`parse_content_encoding`] / [`decode`] — the response half: parse the
//!   comma-separated coding list and undo it, in REVERSE order (the last
//!   coding listed was applied last, so it is undone first).
//! * [`decode_response`] — the in-place entry point the client calls at its
//!   single response choke point.
//! * [`wire_body_len`] — how many body bytes actually crossed the wire, which
//!   is what Chrome's `Network.*` `encodedDataLength` counts (see
//!   [`crate::cdp_types::chrome_encoded_data_length`]).
//!
//! # Deliberate non-goals
//!
//! Buffered decode is the default; KYVELIX-W362A/W378A add a streaming decoder
//! used only by the preload scanner (see [`StreamingDecoder`]). No
//! `Content-Encoding` on REQUESTS — Chrome never sends one.

use std::io::{Read, Write};

use crate::dictionary::{dcb_payload, dcz_payload};
use crate::error::NetError;
use crate::h1::Response;

/// The `Accept-Encoding` value Chrome 131 sends on every ordinary request.
///
/// Fixed string in Chrome's `net` stack (`kAcceptEncoding`), observed live in
/// the captured fixtures: `gzip, deflate, br, zstd` (zstd joined the list in
/// Chrome 123). All four codings are decodable here — `flate2` covers
/// gzip/deflate, `brotli` covers br, `zstd` covers zstd — so advertising one
/// we cannot undo would be a lie the page pays for.
pub const ACCEPT_ENCODING: &str = "gzip, deflate, br, zstd";

/// KYVELIX-W387A: diagnostic A/B switch for the streaming decoder.
///
/// Default ON (the W378A behaviour: a coded HTML document is decoded
/// incrementally so decoded markup reaches the preload scanner mid-download).
/// `KYVELIX_NET_STREAM_DECODE=0` restores the pre-W378A buffered shape: the
/// body is decoded only after transfer, so the scanner sees no markup until
/// the document is complete. Read once per process; the A/B harness runs one
/// process per arm, exactly like a real browser profile restart.
pub(crate) fn streaming_decode_enabled() -> bool {
    crate::envcfg::env().stream_decode
}

/// Hard cap on a decoded body (1 GiB).
///
/// A compression bomb is a remote OOM: a 42x gzip ratio turns a 25 MB
/// response into a 1 GiB allocation, and the crate buffers every body whole.
/// Chrome streams and caps far higher; this cap only exists so a hostile or
/// broken origin cannot take the process down, and it is high enough that no
/// legitimate page body reaches it.
pub const MAX_DECODED_BYTES: u64 = 1 << 30;

/// One content coding from a `Content-Encoding` header value.
///
/// `Identity` is a real token (RFC 9110 §8.4.1: "the identity token ... is
/// always acceptable") and is kept in the list so [`decode`] can apply the
/// remaining codings in the right order without re-parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentCoding {
    /// `gzip` (and the legacy `x-gzip` alias) — RFC 1952.
    Gzip,
    /// `deflate` — the zlib format (RFC 1950), with a raw-stream fallback.
    Deflate,
    /// `br` — RFC 7932.
    Br,
    /// `zstd` — RFC 8878.
    Zstd,
    /// `dcb` — brotli compressed against a registered compression dictionary
    /// (Compression Dictionary Transport, draft-ietf-httpbis-compression-dictionary).
    Dcb,
    /// `dcz` — zstd compressed against a registered compression dictionary.
    Dcz,
    /// `identity` — no transformation.
    Identity,
}

impl ContentCoding {
    /// The canonical token as it appears on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            ContentCoding::Gzip => "gzip",
            ContentCoding::Deflate => "deflate",
            ContentCoding::Br => "br",
            ContentCoding::Zstd => "zstd",
            ContentCoding::Dcb => "dcb",
            ContentCoding::Dcz => "dcz",
            ContentCoding::Identity => "identity",
        }
    }

    /// Whether undoing this coding needs a compression dictionary.
    pub fn needs_dictionary(self) -> bool {
        matches!(self, ContentCoding::Dcb | ContentCoding::Dcz)
    }
}

/// Parse a `Content-Encoding` field value into its coding list.
///
/// The value is a comma-separated list applied in the order given
/// (RFC 9110 §8.4: "an encoding applied ... in the order in which they are
/// listed"), so `gzip, br` means "gzipped, then brotli-compressed" and
/// [`decode`] undoes it in reverse. Empty elements (`gzip,,br`) are skipped
/// the way Chrome's parser skips them; a coding the engine cannot undo is a
/// hard error — handing the page bytes it cannot interpret is exactly the
/// bug this module exists to fix, and Chrome fails the load the same way
/// (`net::ERR_CONTENT_DECODING_FAILED`).
pub fn parse_content_encoding(value: &str) -> Result<Vec<ContentCoding>, NetError> {
    let mut out = Vec::new();
    for token in value.split(',') {
        // Tolerate a stray parameter (`br;foo=bar` is not legal, but a
        // server that emits it should not cost the page its body).
        let name = token.split(';').next().unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        let coding = match name.to_ascii_lowercase().as_str() {
            "gzip" | "x-gzip" => ContentCoding::Gzip,
            "deflate" => ContentCoding::Deflate,
            "br" => ContentCoding::Br,
            "zstd" => ContentCoding::Zstd,
            "dcb" => ContentCoding::Dcb,
            "dcz" => ContentCoding::Dcz,
            "identity" => ContentCoding::Identity,
            other => {
                return Err(NetError::ContentDecoding(format!(
                    "unsupported content coding {other:?}"
                )))
            }
        };
        out.push(coding);
    }
    Ok(out)
}

/// Undo `codings` on `body`, applying them in REVERSE list order.
///
/// `Content-Encoding: gzip, br` was produced by gzipping first and
/// brotli-compressing second, so the br layer comes off first and the gzip
/// layer second. `identity` passes through, and a list that is entirely
/// identity returns the input untouched (no copy).
pub fn decode(body: &[u8], codings: &[ContentCoding]) -> Result<Vec<u8>, NetError> {
    decode_with_dictionary(body, codings, &|_| None)
}

/// [`decode`] with the compression dictionaries available.
///
/// `lookup` maps the SHA-256 a `dcb`/`dcz` payload names to the dictionary
/// bytes registered for it (see [`crate::dictionary::DictionaryStore`]). A
/// dictionary coding whose hash resolves to nothing — no dictionary
/// registered, or one whose content does not hash to what the payload says —
/// is a hard error, exactly as Chrome fails the load with
/// `net::ERR_CONTENT_DECODING_FAILED`.
pub fn decode_with_dictionary(
    body: &[u8],
    codings: &[ContentCoding],
    lookup: &dyn Fn(&[u8; 32]) -> Option<Vec<u8>>,
) -> Result<Vec<u8>, NetError> {
    if codings.iter().all(|c| *c == ContentCoding::Identity) {
        return Ok(body.to_vec());
    }
    let mut data: Vec<u8> = body.to_vec();
    for coding in codings.iter().rev() {
        data = match coding {
            ContentCoding::Identity => data,
            ContentCoding::Gzip => inflate_gzip(&data)?,
            ContentCoding::Deflate => inflate_deflate(&data)?,
            ContentCoding::Br => inflate_brotli(&data)?,
            ContentCoding::Zstd => inflate_zstd(&data)?,
            ContentCoding::Dcb => inflate_dcb(&data, lookup)?,
            ContentCoding::Dcz => inflate_dcz(&data, lookup)?,
        };
    }
    Ok(data)
}

/// Decode one response's body in place (the client's choke point).
///
/// Skipped — with the body left exactly as received — when there is nothing
/// to undo:
///
/// * no body at all (an empty body needs no decoding, and a bodyless status
///   must not be decoded: 1xx, 204 and 304 carry no body per RFC 9110 §6.4.1,
///   so a `Content-Encoding` on them describes nothing);
/// * no `Content-Encoding` header, or one that is empty / `identity`.
///
/// The header itself is LEFT IN PLACE: Chrome reports `Content-Encoding:
/// gzip` in `Network.responseReceived` and exposes it to `fetch()` (it is not
/// a forbidden response-header name), so removing it would diverge from
/// Chrome on every compressed response.
pub fn decode_response(resp: &mut Response) -> Result<(), NetError> {
    decode_response_with_dictionaries(resp, &|_| None)
}

/// [`decode_response`] with the compression dictionaries available.
///
/// This is the form the client calls: it resolves `dcb`/`dcz` through
/// `lookup` while leaving every other coding's behaviour byte-identical.
pub fn decode_response_with_dictionaries(
    resp: &mut Response,
    lookup: &dyn Fn(&[u8; 32]) -> Option<Vec<u8>>,
) -> Result<(), NetError> {
    if resp.body.is_empty() || !body_status(resp.status) {
        return Ok(());
    }
    let Some(value) = resp.header("Content-Encoding") else {
        return Ok(());
    };
    let codings = parse_content_encoding(value)?;
    if codings.is_empty() || codings.iter().all(|c| *c == ContentCoding::Identity) {
        return Ok(());
    }
    resp.body = decode_with_dictionary(&resp.body, &codings, lookup)?;
    Ok(())
}

/// Whether `status` is one that carries a body (RFC 9110 §6.4.1).
fn body_status(status: u16) -> bool {
    !(matches!(status, 204 | 304) || (100..200).contains(&status))
}

// ---------------------------------------------------------------------------
// KYVELIX-W362A: Streaming content decoder for the preload scanner.
// ---------------------------------------------------------------------------
//
// The preload scanner needs DECODED markup bytes as they arrive. When a
// response has `Content-Encoding: gzip` (or br/zstd/deflate), the wire bytes
// are compressed and the scanner cannot read them. This module provides a
// streaming decoder that wraps the same decoders the buffered path uses, but
// feeds compressed chunks incrementally and yields decoded chunks as they
// become available.
//
// The decoder chain is built in REVERSE coding order (same as the buffered
// path): `Content-Encoding: gzip, br` means gzip first then br, so we undo
// br first (outermost decoder) then gzip (innermost).
//
// Implementation: for gzip/deflate we use `flate2::Decompress` directly for
// true incremental decoding. For brotli/zstd we use their `Read` adapters
// with a growable buffer source. Multiple codings are supported by chaining
// decoders: data flows through each decoder in sequence.
// Dictionary codings (dcb/dcz) are NOT supported in streaming mode: they
// require the full dictionary upfront and the payload framing includes the
// hash. A response using dcb/dcz simply won't be scanned speculatively — the
// buffered decode path handles it correctly.

/// KYVELIX-W378A: true incremental gzip/deflate decoder.
///
/// flate2's raw `Decompress` does not expose gzip framing on the pure-Rust
/// backend (`new_gzip` is `any_zlib` only), so the streaming half uses the
/// write-side decoders: compressed chunks are written in and decoded bytes
/// land in an inner `Vec` that is drained after every feed. That keeps the
/// bit-level state across feeds exactly like the read adapter would, without
/// ever mistaking "no input yet" for EOF.
enum DeflateIncremental {
    Gzip(flate2::write::MultiGzDecoder<Vec<u8>>),
    Zlib(flate2::write::ZlibDecoder<Vec<u8>>),
}

impl DeflateIncremental {
    fn new(coding: ContentCoding) -> Self {
        match coding {
            ContentCoding::Gzip => {
                DeflateIncremental::Gzip(flate2::write::MultiGzDecoder::new(Vec::new()))
            }
            _ => DeflateIncremental::Zlib(flate2::write::ZlibDecoder::new(Vec::new())),
        }
    }

    fn process(&mut self, input: &[u8], finish: bool) -> Result<Vec<u8>, NetError> {
        let coding = if matches!(self, DeflateIncremental::Gzip(_)) {
            "gzip"
        } else {
            "deflate"
        };
        match self {
            DeflateIncremental::Gzip(d) => {
                if !input.is_empty() {
                    d.write_all(input)
                        .map_err(|e| NetError::ContentDecoding(format!("{coding}: {e}")))?;
                }
                // Flush (don't `try_finish()`): the write-side decoder has
                // already reached StreamEnd on a complete member, and calling
                // its finish on a finished inflate state errors on zlib-rs.
                // Integrity is validated by the buffered decode that follows;
                // the scanner only needs decoded bytes early.
                let _ = finish;
                d.flush()
                    .map_err(|e| NetError::ContentDecoding(format!("{coding}: {e}")))?;
                Ok(std::mem::take(d.get_mut()))
            }
            DeflateIncremental::Zlib(d) => {
                if !input.is_empty() {
                    d.write_all(input)
                        .map_err(|e| NetError::ContentDecoding(format!("{coding}: {e}")))?;
                }
                let _ = finish;
                d.flush()
                    .map_err(|e| NetError::ContentDecoding(format!("{coding}: {e}")))?;
                Ok(std::mem::take(d.get_mut()))
            }
        }
    }
}

/// KYVELIX-W378A: true incremental brotli decoder (RFC 7932).
struct BrotliIncremental {
    state: brotli::BrotliState<
        brotli::HeapAlloc<u8>,
        brotli::HeapAlloc<u32>,
        brotli::HeapAlloc<brotli::HuffmanCode>,
    >,
    done: bool,
}

impl BrotliIncremental {
    fn new() -> Self {
        Self {
            state: brotli::BrotliState::new(
                brotli::HeapAlloc::default(),
                brotli::HeapAlloc::default(),
                brotli::HeapAlloc::default(),
            ),
            done: false,
        }
    }

    fn process(&mut self, input: &[u8], finish: bool) -> Result<Vec<u8>, NetError> {
        let mut out = Vec::new();
        if self.done && input.is_empty() {
            return Ok(out);
        }
        let mut available_in = input.len();
        let mut input_offset = 0usize;
        let mut total_out = 0usize;
        loop {
            let mut buf = [0u8; 16 * 1024];
            let mut available_out = buf.len();
            let mut output_offset = 0usize;
            let before_in = input_offset;
            let result = brotli::BrotliDecompressStream(
                &mut available_in,
                &mut input_offset,
                input,
                &mut available_out,
                &mut output_offset,
                &mut buf,
                &mut total_out,
                &mut self.state,
            );
            if output_offset > 0 {
                out.extend_from_slice(&buf[..output_offset]);
            }
            match result {
                brotli::BrotliResult::ResultSuccess => {
                    self.done = true;
                    break;
                }
                brotli::BrotliResult::NeedsMoreOutput => continue,
                brotli::BrotliResult::NeedsMoreInput => {
                    if input_offset >= input.len() {
                        if finish {
                            return Err(NetError::ContentDecoding(
                                "brotli: truncated stream at EOF".into(),
                            ));
                        }
                        break;
                    }
                    if input_offset == before_in && output_offset == 0 {
                        break;
                    }
                }
                brotli::BrotliResult::ResultFailure => {
                    return Err(NetError::ContentDecoding("brotli: invalid stream".into()));
                }
            }
        }
        Ok(out)
    }
}

/// KYVELIX-W378A: true incremental zstd decoder (RFC 8878) on top of the raw
/// streaming `DCtx` API. The previous attempt wrapped the `Read` adapter around
/// a growable source; a read that ran the source dry looked like EOF to the
/// adapter, so a chunked feed stopped after the first chunk.
struct ZstdIncremental {
    dec: zstd::stream::raw::Decoder<'static>,
    done: bool,
}

impl ZstdIncremental {
    fn new() -> Result<Self, NetError> {
        Ok(Self {
            dec: zstd::stream::raw::Decoder::new()
                .map_err(|e| NetError::ContentDecoding(format!("zstd: {e}")))?,
            done: false,
        })
    }

    fn process(&mut self, input: &[u8], finish: bool) -> Result<Vec<u8>, NetError> {
        use zstd::stream::raw::{InBuffer, Operation, OutBuffer};
        let mut out = Vec::new();
        if input.is_empty() {
            return Ok(out);
        }
        // A frame that ended exactly at the previous feed's boundary: start
        // the next concatenated frame before handing it new input.
        if self.done {
            self.dec
                .reinit()
                .map_err(|e| NetError::ContentDecoding(format!("zstd: {e}")))?;
            self.done = false;
        }
        let mut inbuf = InBuffer::around(input);
        loop {
            let mut buf = [0u8; 16 * 1024];
            let mut outbuf = OutBuffer::around(&mut buf);
            let before_in = inbuf.pos();
            let remaining = self
                .dec
                .run(&mut inbuf, &mut outbuf)
                .map_err(|e| NetError::ContentDecoding(format!("zstd: {e}")))?;
            let consumed = inbuf.pos() - before_in;
            let produced = outbuf.pos();
            if produced > 0 {
                out.extend_from_slice(&buf[..produced]);
            }
            if remaining == 0 {
                self.done = true;
                // Concatenated frames: reinit and keep going.
                if inbuf.pos() < input.len() {
                    self.dec
                        .reinit()
                        .map_err(|e| NetError::ContentDecoding(format!("zstd: {e}")))?;
                    self.done = false;
                    continue;
                }
                break;
            }
            if inbuf.pos() >= input.len() {
                if finish {
                    return Err(NetError::ContentDecoding(
                        "zstd: truncated stream at EOF".into(),
                    ));
                }
                break;
            }
            if consumed == 0 && produced == 0 {
                break;
            }
        }
        Ok(out)
    }
}

/// Internal streaming decoder for a single coding.
enum CodingDecoder {
    /// gzip/deflate using flate2::Decompress for true streaming.
    Deflate(DeflateIncremental),
    /// brotli using the low-level BrotliDecompressStream state machine.
    Br(BrotliIncremental),
    /// zstd using the raw streaming DCtx API.
    Zstd(ZstdIncremental),
}

impl CodingDecoder {
    fn new(coding: ContentCoding) -> Result<Self, NetError> {
        Ok(match coding {
            ContentCoding::Gzip => CodingDecoder::Deflate(DeflateIncremental::new(ContentCoding::Gzip)),
            ContentCoding::Deflate => CodingDecoder::Deflate(DeflateIncremental::new(ContentCoding::Deflate)),
            ContentCoding::Br => CodingDecoder::Br(BrotliIncremental::new()),
            ContentCoding::Zstd => CodingDecoder::Zstd(ZstdIncremental::new()?),
            ContentCoding::Identity | ContentCoding::Dcb | ContentCoding::Dcz => {
                unreachable!("filtered above")
            }
        })
    }

    fn process(&mut self, input: &[u8], is_finish: bool) -> Result<Vec<u8>, NetError> {
        match self {
            CodingDecoder::Deflate(d) => d.process(input, is_finish),
            CodingDecoder::Br(d) => d.process(input, is_finish),
            CodingDecoder::Zstd(d) => d.process(input, is_finish),
        }
    }
}

/// A streaming decoder for `Content-Encoding` codings.
///
/// Feed compressed chunks via [`StreamingDecoder::feed`]; it returns decoded
/// bytes ready for the preload scanner. Call [`StreamingDecoder::finish`] at
/// EOF to flush any remaining decoded data.
pub struct StreamingDecoder {
    /// The decoder chain (outermost first).
    decoders: Vec<CodingDecoder>,
    /// Whether `finish()` has been called.
    finished: bool,
}

impl StreamingDecoder {
    /// Create a new streaming decoder for `codings`.
    ///
    /// `codings` is the parsed `Content-Encoding` list in header order
    /// (e.g., `[Gzip, Br]` for `Content-Encoding: gzip, br`). The decoder
    /// chain is built in reverse so the last coding is undone first.
    ///
    /// Returns `None` if no streaming decoder is needed (empty codings, only
    /// `Identity`, or unsupported dictionary codings `Dcb`/`Dcz`).
    pub fn new(codings: &[ContentCoding]) -> Result<Option<Self>, NetError> {
        // Filter out identity; if nothing remains, no decoder needed.
        let codings: Vec<ContentCoding> = codings
            .iter()
            .copied()
            .filter(|c| *c != ContentCoding::Identity)
            .collect();
        if codings.is_empty() {
            return Ok(None);
        }
        // Dictionary codings not supported in streaming mode.
        if codings.iter().any(|c| c.needs_dictionary()) {
            return Ok(None);
        }

        // Build decoder chain in REVERSE order (last coding = outermost).
        let mut decoders = Vec::new();
        for coding in codings.iter().rev() {
            decoders.push(CodingDecoder::new(*coding)?);
        }

        Ok(Some(Self {
            decoders,
            finished: false,
        }))
    }

    /// Feed a chunk of compressed data. Returns newly decoded bytes.
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<u8>, NetError> {
        if self.finished {
            return Err(NetError::ContentDecoding("feed after finish".into()));
        }
        if chunk.is_empty() {
            return Ok(Vec::new());
        }
        self.process_chunk(chunk, false)
    }

    /// Signal EOF and return any remaining decoded bytes.
    pub fn finish(&mut self) -> Result<Vec<u8>, NetError> {
        self.finished = true;
        self.process_chunk(&[], true)
    }

    /// Process a chunk through the decoder chain.
    ///
    /// Each decoder's output is the next decoder's input; at EOF every stage
    /// is finished so buffered tail bytes are flushed through the whole chain.
    fn process_chunk(&mut self, input: &[u8], is_finish: bool) -> Result<Vec<u8>, NetError> {
        // KYVELIX-W475A: feed the first decoder straight from the borrowed
        // input instead of copying every chunk into a fresh Vec first.
        let mut iter = self.decoders.iter_mut();
        let Some(first) = iter.next() else {
            return Ok(input.to_vec());
        };
        let mut current_input = first.process(input, is_finish)?;
        for d in iter {
            current_input = d.process(&current_input, is_finish)?;
        }
        Ok(current_input)
    }
}


/// Whether this response's body was content-decoded by [`decode_response`].
///
/// A response that still carries a non-identity `Content-Encoding` reached
/// the caller decoded (an undecodable one errors out instead), so its
/// `body.len()` is the DECODED size and the wire size has to come from
/// elsewhere.
///
/// The status has to carry a body too: a 304 that still names a coding
/// describes a body that was never sent, so its (empty) body length is the
/// honest answer and the declared `Content-Length` must not be substituted.
pub fn body_was_decoded(r: &Response) -> bool {
    body_status(r.status)
        && match r.header("Content-Encoding") {
            Some(v) => {
                let v = v.trim();
                !v.is_empty() && !v.eq_ignore_ascii_case("identity")
            }
            None => false,
        }
}

/// The number of body bytes that crossed the wire for `r`.
///
/// Chrome's `Network.*` `encodedDataLength` counts the bytes it read off the
/// socket — the COMPRESSED body for a `Content-Encoding` response. Once
/// [`decode_response`] has replaced the body with the decoded bytes, the
/// encoded size survives only in the `Content-Length` the origin declared
/// (RFC 9110 §8.6: the length is of the encoded data), so that is what this
/// reports. A response with no `Content-Length` (chunked framing, or a
/// close-delimited body) has no such record; the decoded length is the best
/// available answer there.
pub fn wire_body_len(r: &Response) -> usize {
    if body_was_decoded(r) {
        if let Some(n) = r
            .header("Content-Length")
            .and_then(|v| v.trim().parse::<usize>().ok())
        {
            return n;
        }
    }
    r.body.len()
}

// ---------------------------------------------------------------------------
// Per-coding inflators. Each one is a `Read` adapter plus the size cap, so a
// bomb fails with a typed error instead of an OOM kill.
// ---------------------------------------------------------------------------

/// Read `reader` to end, refusing anything past [`MAX_DECODED_BYTES`].
fn read_capped<R: Read>(reader: R, coding: &str) -> Result<Vec<u8>, NetError> {
    let mut out = Vec::new();
    // One byte over the cap is enough to detect the overflow.
    let mut limited = reader.take(MAX_DECODED_BYTES + 1);
    limited
        .read_to_end(&mut out)
        .map_err(|e| NetError::ContentDecoding(format!("{coding}: {e}")))?;
    if out.len() as u64 > MAX_DECODED_BYTES {
        return Err(NetError::ContentDecoding(format!(
            "{coding}: decoded body exceeds the {MAX_DECODED_BYTES}-byte cap"
        )));
    }
    Ok(out)
}

/// gzip (RFC 1952). `MultiGzDecoder` also accepts concatenated members, which
/// RFC 1952 §2.2 requires a decoder to handle.
fn inflate_gzip(data: &[u8]) -> Result<Vec<u8>, NetError> {
    read_capped(flate2::read::MultiGzDecoder::new(data), "gzip")
}

/// `deflate` (RFC 9110 §8.4.1 names the zlib format, RFC 1950).
///
/// A large share of the web sends the RAW deflate stream (RFC 1951) under the
/// `deflate` token anyway — Apache's `mod_deflate` did for years — and Chrome
/// accepts both, so zlib is tried first and the raw stream is the fallback.
/// The zlib error is the one reported when both fail: it is the spec answer.
fn inflate_deflate(data: &[u8]) -> Result<Vec<u8>, NetError> {
    let zlib_err = match read_capped(flate2::read::ZlibDecoder::new(data), "deflate") {
        Ok(out) => return Ok(out),
        Err(e) => e,
    };
    read_capped(flate2::read::DeflateDecoder::new(data), "deflate").map_err(|_| zlib_err)
}

/// brotli (RFC 7932). The 4 KiB buffer is brotli's own recommended default.
fn inflate_brotli(data: &[u8]) -> Result<Vec<u8>, NetError> {
    read_capped(brotli::Decompressor::new(data, 4096), "br")
}

/// zstd (RFC 8878).
fn inflate_zstd(data: &[u8]) -> Result<Vec<u8>, NetError> {
    let decoder = zstd::stream::read::Decoder::new(data)
        .map_err(|e| NetError::ContentDecoding(format!("zstd: {e}")))?;
    read_capped(decoder, "zstd")
}

/// `dcb` — brotli compressed against a registered compression dictionary.
///
/// The framing is [`crate::dictionary::DCB_MAGIC`], the 32-byte SHA-256 of the
/// dictionary, then an ordinary RFC 7932 brotli stream that was produced with
/// the dictionary attached as a raw LZ77 prefix (`brotli -D`). The hash is
/// what selects the dictionary: a payload naming a hash the store does not
/// hold — a dictionary that was never registered, one that expired, or the
/// deliberately-zeroed hash of the CDT draft's negative tests — fails the
/// decode instead of silently handing the page compressed bytes.
fn inflate_dcb(
    data: &[u8],
    lookup: &dyn Fn(&[u8; 32]) -> Option<Vec<u8>>,
) -> Result<Vec<u8>, NetError> {
    let (hash, stream) = dcb_payload(data).ok_or_else(|| {
        NetError::ContentDecoding(
            "dcb: payload is not \\xffDCB + sha256(dictionary) + brotli".to_string(),
        )
    })?;
    let dict = lookup_dictionary(&hash, lookup, "dcb")?;
    let cell = brotli_dict_cell(&dict)?;
    read_capped(
        brotli::Decompressor::new_with_custom_dict(stream, 4096, cell),
        "dcb",
    )
}

/// `dcz` — zstd compressed against a registered compression dictionary.
///
/// Same framing as [`inflate_dcb`] with zstd's frame magic and RFC 8878's
/// dictionary-attached inflate in place of brotli's.
fn inflate_dcz(
    data: &[u8],
    lookup: &dyn Fn(&[u8; 32]) -> Option<Vec<u8>>,
) -> Result<Vec<u8>, NetError> {
    let (hash, frame) = dcz_payload(data).ok_or_else(|| {
        NetError::ContentDecoding(
            "dcz: payload is not the zstd magic + sha256(dictionary) + zstd frame".to_string(),
        )
    })?;
    let dict = lookup_dictionary(&hash, lookup, "dcz")?;
    let decoder = zstd::stream::read::Decoder::with_dictionary(frame, &dict)
        .map_err(|e| NetError::ContentDecoding(format!("dcz: {e}")))?;
    read_capped(decoder, "dcz")
}

/// Resolve the dictionary a `dcb`/`dcz` payload names, or fail the decode.
///
/// The payload's 32 bytes are SHA-256 of the dictionary content, so the
/// resolved content is re-hashed and must match. In the real path this is a
/// no-op — [`crate::dictionary::DictionaryStore`] keys entries by that very
/// hash — but it turns a mismatched dictionary (a store bug, or a payload
/// naming a hash whose content was replaced) into a typed error instead of
/// silently decompressing against the wrong LZ77 prefix and handing the page
/// garbage.
fn lookup_dictionary(
    hash: &[u8; 32],
    lookup: &dyn Fn(&[u8; 32]) -> Option<Vec<u8>>,
    coding: &str,
) -> Result<Vec<u8>, NetError> {
    let dict = lookup(hash).ok_or_else(|| {
        NetError::ContentDecoding(format!(
            "{coding}: no dictionary registered for {}",
            crate::dictionary::available_dictionary_value(hash)
        ))
    })?;
    if crate::dictionary::sha256(&dict) != *hash {
        return Err(NetError::ContentDecoding(format!(
            "{coding}: dictionary content does not hash to {}",
            crate::dictionary::available_dictionary_value(hash)
        )));
    }
    Ok(dict)
}

/// Copy `dict` into the allocator cell brotli's custom-dictionary API wants.
///
/// `brotli::Decompressor::new_with_custom_dict` takes the dictionary as
/// `<StandardAlloc as Allocator<u8>>::AllocatedMemory` rather than a slice, so
/// the bytes are allocated through the same allocator the decoder uses and
/// copied in. The dictionary is placed at the tail of the decoder's ring
/// buffer, which is what makes backward references into it legal — the exact
/// arrangement `brotli -D` produces on the encode side.
fn brotli_dict_cell(
    dict: &[u8],
) -> Result<<brotli::enc::writer::StandardAlloc as brotli::Allocator<u8>>::AllocatedMemory, NetError>
{
    use brotli::enc::writer::StandardAlloc;
    use brotli::{Allocator, SliceWrapperMut};
    let mut alloc = StandardAlloc::default();
    let mut cell = alloc.alloc_cell(dict.len());
    cell.slice_mut().copy_from_slice(dict);
    Ok(cell)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn gzip_bytes(payload: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(payload).expect("gzip write");
        enc.finish().expect("gzip finish")
    }

    fn zlib_bytes(payload: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(payload).expect("zlib write");
        enc.finish().expect("zlib finish")
    }

    fn raw_deflate_bytes(payload: &[u8]) -> Vec<u8> {
        let mut enc =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(payload).expect("deflate write");
        enc.finish().expect("deflate finish")
    }

    fn brotli_bytes(payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut w = brotli::CompressorWriter::new(&mut out, 4096, 4, 22);
        w.write_all(payload).expect("brotli write");
        drop(w);
        out
    }

    fn zstd_bytes(payload: &[u8]) -> Vec<u8> {
        zstd::stream::encode_all(payload, 3).expect("zstd encode")
    }

    fn resp_with(body: Vec<u8>, encoding: Option<&str>) -> Response {
        let mut r = Response {
            status: 200,
            reason: "OK".into(),
            http_minor: 1,
            headers: crate::headers::Headers::new(),
            body,
            keep_alive: false,
        };
        if let Some(e) = encoding {
            r.headers.append("Content-Encoding", e);
        }
        r
    }

    #[test]
    fn accept_encoding_is_chromes_value() {
        assert_eq!(ACCEPT_ENCODING, "gzip, deflate, br, zstd");
    }

    #[test]
    fn parse_coding_list_and_aliases() {
        assert_eq!(
            parse_content_encoding("gzip").unwrap(),
            vec![ContentCoding::Gzip]
        );
        assert_eq!(
            parse_content_encoding("  BR ,, gzip ").unwrap(),
            vec![ContentCoding::Br, ContentCoding::Gzip],
            "empty list elements are skipped, whitespace trimmed"
        );
        assert_eq!(
            parse_content_encoding("x-gzip").unwrap(),
            vec![ContentCoding::Gzip],
            "x-gzip is the legacy alias for gzip"
        );
        assert_eq!(
            parse_content_encoding("identity").unwrap(),
            vec![ContentCoding::Identity]
        );
        assert!(parse_content_encoding("").unwrap().is_empty());
        let err = parse_content_encoding("gzip, exi").unwrap_err();
        assert!(
            matches!(&err, NetError::ContentDecoding(m) if m.contains("exi")),
            "unsupported coding is a typed error, got {err:?}"
        );
    }

    #[test]
    fn decode_each_coding_roundtrip() {
        let payload = b"kyvelix content-encoding roundtrip payload";
        for (name, coded) in [
            ("gzip", gzip_bytes(payload)),
            ("deflate", zlib_bytes(payload)),
            ("br", brotli_bytes(payload)),
            ("zstd", zstd_bytes(payload)),
        ] {
            let codings = parse_content_encoding(name).unwrap();
            assert_eq!(decode(&coded, &codings).unwrap(), payload, "{name}");
        }
    }

    #[test]
    fn decode_raw_deflate_fallback() {
        // The raw RFC 1951 stream many servers send under `deflate`.
        let payload = b"raw deflate payload";
        let codings = parse_content_encoding("deflate").unwrap();
        assert_eq!(
            decode(&raw_deflate_bytes(payload), &codings).unwrap(),
            payload
        );
    }

    #[test]
    fn decode_multi_coding_is_reverse_order() {
        // `gzip, br` = gzip first, br second → undo br, then gzip.
        let payload = b"layered codings";
        let inner = gzip_bytes(payload);
        let outer = brotli_bytes(&inner);
        let codings = parse_content_encoding("gzip, br").unwrap();
        assert_eq!(decode(&outer, &codings).unwrap(), payload);
        // The opposite reading — "br first, then gzip" — must NOT decode the
        // same bytes: it would try to gunzip brotli output.
        let swapped = vec![ContentCoding::Br, ContentCoding::Gzip];
        assert!(
            decode(&outer, &swapped).is_err(),
            "the coding order is significant, not a set"
        );
    }

    #[test]
    fn decode_identity_passthrough_and_empty_list() {
        let payload = b"plain bytes";
        assert_eq!(
            decode(payload, &[ContentCoding::Identity]).unwrap(),
            payload
        );
        assert_eq!(decode(payload, &[]).unwrap(), payload);
    }

    #[test]
    fn corrupt_stream_is_a_typed_error() {
        let codings = parse_content_encoding("gzip").unwrap();
        let err = decode(b"this is not gzip at all", &codings).unwrap_err();
        assert!(
            matches!(err, NetError::ContentDecoding(_)),
            "corrupt gzip must be a typed error, got {err:?}"
        );
        // A truncated member fails too.
        let full = gzip_bytes(b"truncate me please, I am long enough");
        let err = decode(&full[..full.len() / 2], &codings).unwrap_err();
        assert!(matches!(err, NetError::ContentDecoding(_)));
    }

    #[test]
    fn decode_response_skips_bodyless_statuses() {
        for status in [100u16, 101, 204, 304] {
            let mut r = resp_with(gzip_bytes(b"x"), Some("gzip"));
            r.status = status;
            decode_response(&mut r).expect("no decode on a bodyless status");
            assert_eq!(r.body, gzip_bytes(b"x"), "status {status} untouched");
        }
    }

    #[test]
    fn decode_response_in_place_and_keeps_the_header() {
        let payload = b"<html>decoded</html>";
        let mut r = resp_with(gzip_bytes(payload), Some("gzip"));
        decode_response(&mut r).unwrap();
        assert_eq!(r.body, payload);
        assert_eq!(
            r.header("Content-Encoding"),
            Some("gzip"),
            "Chrome keeps the header on the reported response"
        );
    }

    #[test]
    fn decode_response_identity_and_absent_are_noops() {
        let mut r = resp_with(b"plain".to_vec(), None);
        decode_response(&mut r).unwrap();
        assert_eq!(r.body, b"plain");
        let mut r = resp_with(b"plain".to_vec(), Some("identity"));
        decode_response(&mut r).unwrap();
        assert_eq!(r.body, b"plain");
        let mut r = resp_with(b"plain".to_vec(), Some("  "));
        decode_response(&mut r).unwrap();
        assert_eq!(r.body, b"plain");
    }

    #[test]
    fn wire_body_len_prefers_the_declared_encoded_length() {
        let payload = b"x".repeat(4096);
        let coded = gzip_bytes(&payload);
        let mut r = resp_with(coded.clone(), Some("gzip"));
        r.headers.append("Content-Length", coded.len().to_string());
        decode_response(&mut r).unwrap();
        assert_eq!(r.body.len(), payload.len(), "body is decoded");
        assert_eq!(
            wire_body_len(&r),
            coded.len(),
            "the wire size is the encoded Content-Length"
        );

        // No Content-Encoding: the body IS the wire body.
        let mut r = resp_with(payload.clone(), None);
        r.headers
            .append("Content-Length", payload.len().to_string());
        assert_eq!(wire_body_len(&r), payload.len());

        // Decoded but chunked (no Content-Length): best available answer.
        let r = resp_with(payload.clone(), Some("gzip"));
        assert_eq!(wire_body_len(&r), payload.len());

        // A 304 names a coding but carries no body: the declared length must
        // NOT be substituted for the empty body.
        let mut r = resp_with(Vec::new(), Some("gzip"));
        r.status = 304;
        r.headers.append("Content-Length", "999");
        assert_eq!(wire_body_len(&r), 0, "a 304 has no body to count");
    }

    // -----------------------------------------------------------------------
    // KYVELIX-W247A: the dictionary codings, `dcb` and `dcz`.
    //
    // The payloads below are the WPT suite's own fixtures, byte for byte, from
    // `third_party/wpt/fetch/compression-dictionary/resources/compressed-data.py`
    // (generated there with `brotli --stdout -D /tmp/dict` and `zstd -D /tmp/dict`
    // over `This is a test dictionary.\n`). Decoding them is interop with the
    // real encoders, not a self-consistency round trip.
    // -----------------------------------------------------------------------

    /// The WPT fixture dictionary and its SHA-256.
    const WPT_DICT: &[u8] = b"This is a test dictionary.\n";
    const WPT_DICT_HASH_HEX: &str =
        "53969bcf5e960e0edbf0a4bdde6b0b3e9381e156de7f5b91ce8391624270f416";

    /// `dcb_data` — 75 bytes of magic + hash + brotli stream.
    const WPT_DCB: &str = "ff44434253969bcf5e960e0edbf0a4bdde6b0b3e9381e156de7f5b91ce8391624270f416a198018062a44c1ddf12848caec2ca6022076e810514c9b7c3448ebc16e0150eecc1ee34333e0d";
    /// `dcz_data` — 83 bytes of zstd magic + hash + zstd frame.
    const WPT_DCZ: &str = "5e2a4d182000000053969bcf5e960e0edbf0a4bdde6b0b3e9381e156de7f5b91ce8391624270f41628b52ffd2434f5000098636f6d70726573736564617461207573696e67030059f97354462726109e99f2bc";
    /// `large_dcb_data` — 93 bytes.
    const WPT_LARGE_DCB: &str = "ff44434253969bcf5e960e0edbf0a4bdde6b0b3e9381e156de7f5b91ce8391624270f416a1d80a002feab65417d2631f3a7910856fb001076e414ac342b4e9b0011771947ce9af81dcdec0c8c1668834035e7f8c8e466fc948abc8712c";
    /// `large_dcz_data` — 117 bytes.
    const WPT_LARGE_DCZ: &str = "5e2a4d182000000053969bcf5e960e0edbf0a4bdde6b0b3e9381e156de7f5b91ce8391624270f41628b52ffd645c00fd0100f4022064646974696f6e616c617461207468617420616c736f207265666572656e6365732074686520636f6e74656e742e0400602d72352bbb3ca0ceed19040c4b9e2f";

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex byte"))
            .collect()
    }

    /// A lookup closure that resolves only the WPT fixture dictionary.
    fn wpt_lookup() -> impl Fn(&[u8; 32]) -> Option<Vec<u8>> {
        |hash: &[u8; 32]| (crate::dictionary::sha256(WPT_DICT) == *hash).then(|| WPT_DICT.to_vec())
    }

    #[test]
    fn dcb_decodes_the_wpt_fixture() {
        let payload = hex(WPT_DCB);
        assert_eq!(payload.len(), 75);
        let codings = parse_content_encoding("dcb").unwrap();
        let out = decode_with_dictionary(&payload, &codings, &wpt_lookup()).expect("dcb decode");
        assert_eq!(out, b"This is compressed test data using a test dictionary");
    }

    #[test]
    fn dcz_decodes_the_wpt_fixture() {
        let payload = hex(WPT_DCZ);
        assert_eq!(payload.len(), 83);
        let codings = parse_content_encoding("dcz").unwrap();
        let out = decode_with_dictionary(&payload, &codings, &wpt_lookup()).expect("dcz decode");
        assert_eq!(out, b"This is compressed test data using a test dictionary");
    }

    #[test]
    fn large_dcb_and_dcz_decode_the_wpt_fixtures() {
        let expected: Vec<u8> = {
            let mut v = Vec::new();
            for _ in 0..10 {
                v.extend_from_slice(b"This is a test dictionary. ");
            }
            v.extend_from_slice(
                b"This is additional test data that also references the test dictionary content.",
            );
            v
        };

        let payload = hex(WPT_LARGE_DCB);
        assert_eq!(payload.len(), 93);
        let codings = parse_content_encoding("dcb").unwrap();
        assert_eq!(
            decode_with_dictionary(&payload, &codings, &wpt_lookup()).expect("large dcb"),
            expected
        );

        let payload = hex(WPT_LARGE_DCZ);
        assert_eq!(payload.len(), 117);
        let codings = parse_content_encoding("dcz").unwrap();
        assert_eq!(
            decode_with_dictionary(&payload, &codings, &wpt_lookup()).expect("large dcz"),
            expected
        );
    }

    #[test]
    fn dictionary_coding_needs_the_dictionary_its_hash_names() {
        let payload = hex(WPT_DCB);
        let codings = parse_content_encoding("dcb").unwrap();

        // Nothing registered at all.
        let err = decode_with_dictionary(&payload, &codings, &|_| None).unwrap_err();
        assert!(
            matches!(&err, NetError::ContentDecoding(m) if m.contains("no dictionary registered")),
            "got {err:?}"
        );

        // A dictionary IS registered, but a different one: the payload's hash
        // names the fixture dictionary, and this is not it. The resolved
        // content is re-hashed and rejected rather than used as an LZ77 prefix
        // that would decompress to garbage.
        let err = decode_with_dictionary(&payload, &codings, &|_| {
            Some(b"some other dictionary".to_vec())
        })
        .unwrap_err();
        assert!(
            matches!(&err, NetError::ContentDecoding(m) if m.contains("does not hash to")),
            "a dictionary that does not hash to the payload's id must fail, got {err:?}"
        );
    }

    #[test]
    fn a_zeroed_dictionary_hash_fails_like_chrome() {
        // The CDT draft's negative fixtures zero the 32 hash bytes; Chrome
        // fails the load with ERR_CONTENT_DECODING_FAILED.
        let mut payload = hex(WPT_DCB);
        for b in payload.iter_mut().skip(4).take(32) {
            *b = 0;
        }
        let codings = parse_content_encoding("dcb").unwrap();
        let err = decode_with_dictionary(&payload, &codings, &wpt_lookup()).unwrap_err();
        assert!(
            matches!(err, NetError::ContentDecoding(_)),
            "a zeroed hash must not decode, got {err:?}"
        );
    }

    #[test]
    fn dictionary_codings_reject_unframed_bodies() {
        let codings = parse_content_encoding("dcb").unwrap();
        assert!(
            decode_with_dictionary(b"not a dcb payload at all", &codings, &wpt_lookup()).is_err()
        );
        // Right magic, truncated before the hash is complete.
        assert!(decode_with_dictionary(
            &[0xff, b'D', b'C', b'B', 1, 2, 3],
            &codings,
            &wpt_lookup()
        )
        .is_err());

        let codings = parse_content_encoding("dcz").unwrap();
        assert!(
            decode_with_dictionary(b"not a dcz payload at all", &codings, &wpt_lookup()).is_err()
        );
    }

    #[test]
    fn a_dictionary_response_may_itself_be_compressed() {
        // The CDT draft's "dictionary-compressed dictionary" case: the
        // `Use-As-Dictionary` response carries `Content-Encoding: gzip` (or br,
        // zstd, dcb, dcz) and its DECODED body is the dictionary content.
        let mut dict_resp = resp_with(gzip_bytes(WPT_DICT), Some("gzip"));
        dict_resp
            .headers
            .append("Use-As-Dictionary", "match=\"/fetch/*\"");
        decode_response(&mut dict_resp).expect("decode the dictionary response");
        assert_eq!(
            dict_resp.body, WPT_DICT,
            "the dictionary content is the decoded body"
        );

        // ...and a dcb body compressed against that dictionary then decodes.
        let payload = hex(WPT_DCB);
        let codings = parse_content_encoding("dcb").unwrap();
        let lookup = |hash: &[u8; 32]| {
            (crate::dictionary::sha256(&dict_resp.body) == *hash).then(|| dict_resp.body.clone())
        };
        assert_eq!(
            decode_with_dictionary(&payload, &codings, &lookup).expect("dcb after a gzip dict"),
            b"This is compressed test data using a test dictionary"
        );
    }

    #[test]
    fn the_wpt_dictionary_hash_is_the_one_the_module_computes() {
        assert_eq!(
            crate::dictionary::available_dictionary_value(&crate::dictionary::sha256(WPT_DICT)),
            ":U5abz16WDg7b8KS93msLPpOB4Vbef1uRzoORYkJw9BY=:",
            "the fixture's kDefaultDictionaryHashBase64"
        );
        assert_eq!(
            crate::dictionary::sha256(WPT_DICT)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            WPT_DICT_HASH_HEX
        );
    }

    // ---------------------------------------------------------------------------
    // KYVELIX-W362A: StreamingDecoder tests.
    // ---------------------------------------------------------------------------

    #[test]
    fn streaming_decoder_gzip_roundtrip() {
        let payload = b"<html><head><link rel=\"stylesheet\" href=\"style.css\"></head><body><img src=\"logo.png\"></body></html>";
        let gzipped = gzip_bytes(payload);
        let codings = parse_content_encoding("gzip").unwrap();
        let mut decoder = StreamingDecoder::new(&codings).expect("decoder created").expect("decoder exists");
        // KYVELIX-W378A: true incremental decode — a complete member yields
        // its bytes on the feed that completed it, not only at finish.
        let decoded = decoder.feed(&gzipped).expect("feed");
        assert_eq!(decoded, payload, "gzip decodes on feed");
        assert!(decoder.finish().expect("finish").is_empty());
    }

    #[test]
    fn streaming_decoder_gzip_incremental() {
        let payload = b"<html><head><link rel=\"stylesheet\" href=\"style.css\"></head><body><img src=\"logo.png\"></body></html>";
        let gzipped = gzip_bytes(payload);
        let codings = parse_content_encoding("gzip").unwrap();
        let mut decoder = StreamingDecoder::new(&codings).expect("decoder created").expect("decoder exists");
        // Feed in multiple small chunks.
        let chunk_size = 10;
        let mut total_decoded = Vec::new();
        for chunk in gzipped.chunks(chunk_size) {
            let decoded = decoder.feed(chunk).expect("feed");
            total_decoded.extend(decoded);
        }
        let decoded = decoder.finish().expect("finish");
        total_decoded.extend(decoded);
        assert_eq!(total_decoded, payload, "incremental feed decodes correctly");
    }

    #[test]
    fn streaming_decoder_brotli_roundtrip() {
        let payload = b"<html><body>brotli test</body></html>";
        let compressed = brotli_bytes(payload);
        let codings = parse_content_encoding("br").unwrap();
        let mut decoder = StreamingDecoder::new(&codings).expect("decoder created").expect("decoder exists");
        let decoded = decoder.feed(&compressed).expect("feed");
        assert_eq!(decoded, payload, "brotli decodes on feed");
        assert!(decoder.finish().expect("finish").is_empty());
    }

    #[test]
    fn streaming_decoder_zstd_roundtrip() {
        let payload = b"<html><body>zstd test</body></html>";
        let compressed = zstd_bytes(payload);
        let codings = parse_content_encoding("zstd").unwrap();
        let mut decoder = StreamingDecoder::new(&codings).expect("decoder created").expect("decoder exists");
        let decoded = decoder.feed(&compressed).expect("feed");
        assert_eq!(decoded, payload, "zstd decodes on feed");
        assert!(decoder.finish().expect("finish").is_empty());
    }

    #[test]
    fn streaming_decoder_multi_coding_gzip_br() {
        // Content-Encoding: gzip, br -> br applied last, so undo br first then gzip.
        let payload = b"<html><body>multi coding</body></html>";
        let gzipped = gzip_bytes(payload);
        let compressed = brotli_bytes(&gzipped);
        let codings = parse_content_encoding("gzip, br").unwrap();
        let mut decoder = StreamingDecoder::new(&codings).expect("decoder created").expect("decoder exists");
        let decoded = decoder.feed(&compressed).expect("feed");
        assert_eq!(decoded, payload, "chained codings decode on feed");
        assert!(decoder.finish().expect("finish").is_empty());
    }

    #[test]
    fn streaming_decoder_identity_returns_none() {
        let codings = parse_content_encoding("identity").unwrap();
        let decoder = StreamingDecoder::new(&codings).expect("ok");
        assert!(decoder.is_none(), "identity coding returns None");
    }

    #[test]
    fn streaming_decoder_empty_returns_none() {
        let codings = parse_content_encoding("").unwrap();
        let decoder = StreamingDecoder::new(&codings).expect("ok");
        assert!(decoder.is_none(), "empty coding list returns None");
    }

    #[test]
    fn streaming_decoder_dcb_returns_none() {
        let codings = parse_content_encoding("dcb").unwrap();
        let decoder = StreamingDecoder::new(&codings).expect("ok");
        assert!(decoder.is_none(), "dcb coding returns None (not supported)");
    }

    #[test]
    fn streaming_decoder_dcz_returns_none() {
        let codings = parse_content_encoding("dcz").unwrap();
        let decoder = StreamingDecoder::new(&codings).expect("ok");
        assert!(decoder.is_none(), "dcz coding returns None (not supported)");
    }

    #[test]
    fn streaming_decoder_large_payload_survives_chunking() {
        // > the decoder's 16 KiB output window: exercises the "output buffer
        // full, more input remains" path for all three codecs.
        let payload: Vec<u8> = (0..80_000u32).map(|i| (i % 251) as u8).collect();
        for (token, blob) in [
            ("gzip", gzip_bytes(&payload)),
            ("br", brotli_bytes(&payload)),
            ("zstd", zstd_bytes(&payload)),
        ] {
            let codings = parse_content_encoding(token).unwrap();
            let mut decoder = StreamingDecoder::new(&codings)
                .expect("decoder created")
                .expect("decoder exists");
            let mut got = Vec::new();
            for chunk in blob.chunks(7) {
                got.extend(decoder.feed(chunk).expect("feed"));
            }
            got.extend(decoder.finish().expect("finish"));
            assert_eq!(got, payload, "{token} chunked roundtrip");
        }
    }

    #[test]
    fn streaming_decoder_feed_after_finish_errors() {
        let codings = parse_content_encoding("gzip").unwrap();
        let mut decoder = StreamingDecoder::new(&codings).expect("decoder created").expect("decoder exists");
        let _ = decoder.finish().expect("finish");
        let err = decoder.feed(b"more").unwrap_err();
        assert!(matches!(err, NetError::ContentDecoding(m) if m.contains("feed after finish")));
    }
}
