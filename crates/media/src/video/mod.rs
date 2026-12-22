//! Video container probing — `videoWidth` / `videoHeight` / `duration` /
//! codec from container headers only (KYVELIX-W174A).
//!
//! Before this module the engine had **no** video container parser at all:
//! `<video>` metadata (`videoWidth`, `videoHeight`, `duration`) was a stub,
//! so WPT media tests and any page reading element geometry before playback
//! saw zeros. This module lands the engine-side half of that gap — the same
//! shape as [`crate::image::dims_from_bytes`] for `<img>`:
//!
//! ```text
//!  encoded bytes ──▶ probe_video() ──▶ VideoMeta { width, height, duration, codec }
//!                                            │
//!                                            ├─▶ HTMLVideoElement videoWidth/videoHeight
//!                                            ├─▶ HTMLMediaElement duration (seconds)
//!                                            └─▶ canPlayType() codec hint
//! ```
//!
//! ## Format support (headers only — no decode)
//!
//! | format | parser | fields read |
//! |--------|--------|-------------|
//! | MP4 / ISO-BMFF | [`mp4`] | `moov/mvhd` (timescale + duration), `trak/tkhd` (16.16 width/height), `mdia/minf/stbl/stsd` (sample-entry fourcc) |
//! | WebM / Matroska (EBML) | [`webm`] | `Segment/Info` (Duration, TimecodeScale), `Tracks/TrackEntry/Video` (PixelWidth, PixelHeight), `CodecID` |
//! | HLS (m3u8) playlists | [`hls`] | master (`EXT-X-STREAM-INF`) and media (`EXTINF`) playlists, URI resolution, segment classification |
//! | fMP4 / ISO-BMFF segments | [`fmp4`] | box tree (`ftyp`/`moov`/`mdat`/`moof`/`traf`), init-vs-media classification, media byte ranges (KYVELIX-W248A) |
//!
//! Container parsing only — no bitstream decode, so no codec crate is
//! needed and no new dependency is added (same in-tree policy as the
//! GIF/BMP/WAV parsers). Fragmented MP4 (DASH/HLS, `moof`-based) is out of
//! scope: those files carry no samples in `moov`, so `duration` is reported
//! as unknown ([`f64::INFINITY`]) and the geometry still comes from `tkhd`.
//!
//! ## cdp-facing surface (KYVELIX-W236A)
//!
//! [`parse_playlist`] / [`parse_playlist_with_base`] are the entry points
//! the CDP layer uses for `<video>` HLS sources; they return a [`Playlist`]
//! (master or media) with segment URIs resolved against the fetch URL,
//! byte ranges and `#EXT-X-MAP` init segments attached. [`classify_segment`]
//! accepts either a URI string (extension heuristic) or raw bytes
//! ([`classify_segment_bytes`], content sniffing) and buckets the segment
//! as media / non-media / unknown — the signal the ORB and the
//! `canPlayType` wiring need.
//!
//! ## Budgets
//!
//! Every size/count read from the container is validated against the bytes
//! actually present **before** it is used, and every scan loop is bounded
//! ([`MAX_VIDEO_BYTES`], per-level element budgets in the parsers). Nothing
//! is allocated from an attacker-controlled count: the only heap allocation
//! on the success path is the codec string (≤ 64 bytes).

pub mod fmp4;
pub mod hls;
pub mod mp4;
pub mod webm;

pub use fmp4::{
    classify_media_segment, classify_media_segment_uri, fourcc_string, is_fmp4_segment, parse_fmp4,
    scan_fmp4_boxes, ByteRange, ByteRangeSpec, ContentRange, Fmp4Box, Fmp4Error, Fmp4Fragment,
    Fmp4Segment, Fmp4Track, MediaSegmentKind, SegmentRanges, MAX_FMP4_BYTES,
};
pub use hls::{
    classify_segment, classify_segment_bytes, classify_segment_uri, is_hls_playlist, parse_hls,
    parse_playlist, parse_playlist_with_base, resolve_uri, HlsError, HlsMap, HlsMasterPlaylist,
    HlsMediaPlaylist, HlsPlaylist, HlsSegment, HlsVariant, Playlist, SegmentKind, SegmentSource,
    MAX_HLS_BYTES,
};
pub use mp4::probe_mp4;
pub use webm::probe_webm;

use thiserror::Error;

/// Largest video payload we will look at, in bytes. A probe only reads
/// headers, but a hostile "video" could be arbitrarily large; refusing past
/// this bound keeps the scan off the OOM path. 1 GiB is far beyond any
/// `<video>` source this engine probes.
pub const MAX_VIDEO_BYTES: usize = 1 << 30;

/// Largest width/height a container may claim. Real video tops out around
/// 16K (15360×8640); anything past this bound is corrupt data, not a
/// plausible display geometry.
pub const MAX_VIDEO_DIMENSION: u32 = 1 << 20;

/// Container families [`probe_video`] understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoFormat {
    /// ISO-BMFF base media (`.mp4`, `.mov`, `.m4v`) — `ftyp`/`moov` boxes.
    Mp4,
    /// EBML family (`.webm`, `.mkv`) — `1A45DFA3` EBML header.
    WebM,
}

impl VideoFormat {
    /// Lowercase container name, as `canPlayType`/MIME wiring spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::WebM => "webm",
        }
    }
}

impl std::fmt::Display for VideoFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Metadata extracted from a video container header.
///
/// Mirrors the `HTMLVideoElement` / `HTMLMediaElement` attribute set a page
/// can read before (or without) playback: `videoWidth`/`videoHeight` for the
/// display geometry, `duration` in seconds, and the codec identifier for
/// `canPlayType`-style decisions.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoMeta {
    /// Coded display width in pixels (`tkhd` 16.16 fixed point / EBML
    /// `PixelWidth`).
    pub width: u32,
    /// Coded display height in pixels.
    pub height: u32,
    /// Duration in seconds. [`f64::INFINITY`] when the container declares
    /// the duration unknown (MP4 `mvhd` all-ones duration, WebM without a
    /// `Duration` element) — the same value `HTMLMediaElement.duration`
    /// reports for a stream of unknown length.
    pub duration: f64,
    /// Codec identifier: the MP4 sample-entry fourcc (`avc1`, `hvc1`,
    /// `av01`, `vp09`, …) or the WebM `CodecID` string (`V_VP8`, `V_VP9`,
    /// `V_AV1`, …). `"unknown"` when the container omits it.
    pub codec: String,
    /// Which container family the bytes came from.
    pub format: VideoFormat,
}

impl VideoMeta {
    /// Assemble metadata (used by the parsers; `codec` accepts anything
    /// string-like so parsers can pass `&[u8]`-derived lossy strings).
    pub fn new(
        width: u32,
        height: u32,
        duration: f64,
        codec: impl Into<String>,
        format: VideoFormat,
    ) -> Self {
        Self {
            width,
            height,
            duration,
            codec: codec.into(),
            format,
        }
    }
}

/// Why a video container could not be probed.
///
/// The variants map onto the `HTMLMediaElement` error states closely enough
/// for a host fn to pick a `DOMException` name:
/// [`Unsupported`](VideoProbeError::Unsupported) → `NotSupportedError`
/// ("cannot play this container"), [`Truncated`](VideoProbeError::Truncated)
/// / [`Invalid`](VideoProbeError::Invalid) → corrupt-data
/// `MediaError` (`MEDIA_ERR_SRC_NOT_SUPPORTED`-ish),
/// [`TooLarge`](VideoProbeError::TooLarge) → quota.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VideoProbeError {
    #[error("video data too large: {detail}")]
    TooLarge { detail: String },
    #[error("truncated {format} data: {detail}")]
    Truncated {
        format: &'static str,
        detail: String,
    },
    #[error("invalid {format} data: {detail}")]
    Invalid {
        format: &'static str,
        detail: String,
    },
    #[error("unsupported {format}: {detail}")]
    Unsupported {
        format: &'static str,
        detail: String,
    },
}

/// Reject display geometry no real video claims (corrupt data, not a
/// plausible size). Shared by both container parsers.
pub(crate) fn check_dimensions(width: u32, height: u32) -> Result<(), VideoProbeError> {
    if width == 0 || height == 0 {
        return Err(unsupported("video", "zero display size"));
    }
    if width > MAX_VIDEO_DIMENSION || height > MAX_VIDEO_DIMENSION {
        return Err(invalid(
            "video",
            format!("implausible display size {width}x{height}"),
        ));
    }
    Ok(())
}

/// Truncated-container error helper (parser-internal).
pub(crate) fn truncated(format: &'static str, detail: impl Into<String>) -> VideoProbeError {
    VideoProbeError::Truncated {
        format,
        detail: detail.into(),
    }
}

/// Malformed-container error helper (parser-internal).
pub(crate) fn invalid(format: &'static str, detail: impl Into<String>) -> VideoProbeError {
    VideoProbeError::Invalid {
        format,
        detail: detail.into(),
    }
}

/// Container/codec-we-don't-understand error helper (parser-internal).
pub(crate) fn unsupported(format: &'static str, detail: impl Into<String>) -> VideoProbeError {
    VideoProbeError::Unsupported {
        format,
        detail: detail.into(),
    }
}

/// Probe a video container for its display geometry, duration and codec.
///
/// Sniffs the container signature (EBML magic for WebM/Matroska, ISO-BMFF
/// box layout for MP4) and parses headers only — no decode, no codec crate.
/// See the [module docs](self) for the exact boxes/elements read.
pub fn probe_video(data: &[u8]) -> Result<VideoMeta, VideoProbeError> {
    probe_video_within(data, MAX_VIDEO_BYTES)
}

/// [`probe_video`] with a caller-supplied byte budget.
///
/// The engine calls [`probe_video`]; this variant exists so embedders with
/// a tighter memory budget (and the tests) can lower the ceiling without
/// duplicating the sniffing logic.
pub fn probe_video_within(
    data: &[u8],
    max_bytes: usize,
) -> Result<VideoMeta, VideoProbeError> {
    if data.len() > max_bytes {
        return Err(VideoProbeError::TooLarge {
            detail: format!(
                "{} bytes exceeds the {max_bytes}-byte video probe limit",
                data.len()
            ),
        });
    }
    if data.len() < 4 {
        return Err(truncated(
            "unknown",
            format!("need at least 4 signature bytes, got {}", data.len()),
        ));
    }

    // WebM / Matroska: the EBML header element ID 0x1A45DFA3.
    if data.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return webm::probe_webm(data);
    }

    // ISO-BMFF: 32-bit box size + 4-byte box type at offset 4. Real files
    // start with `ftyp`; muxers also legally emit `moov`/`mdat`/`free`/
    // `skip`/`wide`/`styp`/`moof` first, so accept the whole top-level set.
    if data.len() >= 8 && is_mp4_box_type(&data[4..8]) && sane_leading_box_size(data) {
        return mp4::probe_mp4(data);
    }

    Err(unsupported(
        "unknown",
        "unrecognized container signature (expected MP4 or WebM)",
    ))
}

/// Top-level ISO-BMFF box types a file may legally start with.
fn is_mp4_box_type(typ: &[u8]) -> bool {
    matches!(
        typ,
        b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"styp" | b"moof" | b"sidx"
            | b"emsg" | b"pdin"
    )
}

/// The first box's size field must be 0 (to-end-of-file), 1 (64-bit
/// largesize follows) or ≥ 8 — anything else is not an ISO-BMFF stream.
fn sane_leading_box_size(data: &[u8]) -> bool {
    let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    size == 0 || size == 1 || size >= 8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_short_input_is_truncated() {
        assert!(matches!(
            probe_video(&[]),
            Err(VideoProbeError::Truncated { .. })
        ));
        assert!(matches!(
            probe_video(&[0x00, 0x00, 0x00]),
            Err(VideoProbeError::Truncated { .. })
        ));
    }

    #[test]
    fn unknown_signature_is_unsupported() {
        // Random bytes that match neither container.
        let junk = [
            0x50, 0x4B, 0x03, 0x04, 0x14, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00,
        ];
        assert!(matches!(
            probe_video(&junk),
            Err(VideoProbeError::Unsupported { .. })
        ));
        // A plausible-looking but non-container box type.
        let mut bogus = vec![0x00, 0x00, 0x00, 0x08, b'X', b'Y', b'Z', b'W', 0, 0, 0, 0];
        assert!(probe_video(&bogus).is_err());
        bogus[4..8].copy_from_slice(b"junk");
        assert!(probe_video(&bogus).is_err());
    }

    #[test]
    fn byte_budget_is_enforced_before_parsing() {
        // 32 bytes of a valid MP4 prefix, probed with a 16-byte ceiling.
        let mut data = vec![0u8; 32];
        data[4..8].copy_from_slice(b"ftyp");
        let err = probe_video_within(&data, 16).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::TooLarge { .. }),
            "expected TooLarge, got {err:?}"
        );
        // The same bytes under the default budget fall through to parsing
        // (and fail there, not on the budget).
        assert!(!matches!(
            probe_video(&data),
            Err(VideoProbeError::TooLarge { .. })
        ));
    }

    #[test]
    fn dispatch_routes_to_the_right_parser() {
        // EBML magic routes to the WebM parser: the truncated header fails
        // there (not in the sniffer), which proves the route.
        let webm_prefix = [0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x00];
        let err = probe_video(&webm_prefix).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Truncated { format: "WebM", .. }),
            "expected the WebM parser to see the EBML magic, got {err:?}"
        );

        // An ISO-BMFF leading box routes to the MP4 parser, which reports
        // the missing moov rather than an unrecognized signature.
        let mp4_prefix = [0x00, 0x00, 0x00, 0x08, b'f', b't', b'y', b'p'];
        let err = probe_video(&mp4_prefix).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Unsupported { format: "MP4", .. }),
            "expected the MP4 parser to see the ftyp box, got {err:?}"
        );
    }

    #[test]
    fn format_names() {
        assert_eq!(VideoFormat::Mp4.as_str(), "mp4");
        assert_eq!(VideoFormat::WebM.as_str(), "webm");
        assert_eq!(VideoFormat::Mp4.to_string(), "mp4");
        assert_eq!(VideoFormat::WebM.to_string(), "webm");
    }

    #[test]
    fn mp4_box_type_sniffing() {
        assert!(is_mp4_box_type(b"ftyp"));
        assert!(is_mp4_box_type(b"moov"));
        assert!(is_mp4_box_type(b"mdat"));
        assert!(!is_mp4_box_type(b"junk"));
        assert!(!is_mp4_box_type(b"webm"));
    }

    #[test]
    fn leading_box_size_sniffing() {
        let mut d = vec![0x00, 0x00, 0x00, 0x08, b'f', b't', b'y', b'p'];
        assert!(sane_leading_box_size(&d));
        d[0..4].copy_from_slice(&0u32.to_be_bytes());
        assert!(sane_leading_box_size(&d));
        d[0..4].copy_from_slice(&1u32.to_be_bytes());
        assert!(sane_leading_box_size(&d));
        d[0..4].copy_from_slice(&7u32.to_be_bytes());
        assert!(!sane_leading_box_size(&d));
    }
}