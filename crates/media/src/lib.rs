//! media — Audio/video decode, MSE, EME, codecs, pipeline.
//! M-tier: image header parsing for intrinsic dimensions, media element stubs.
//!
//! Audio decode landed in KYVELIX-W151A: [`audio::decode_audio_data`] turns
//! encoded bytes into an [`AudioBuffer`] (WAV today; Ogg/MP3/WebM need a
//! codec crate, see [`audio::wav::CODEC_NOTE`]).
//!
//! Video container probing landed in KYVELIX-W174A: [`video::probe_video`]
//! reads `videoWidth` / `videoHeight` / `duration` / codec out of MP4 and
//! WebM headers (no decode), the `<video>` counterpart of
//! [`dims_from_bytes`] for `<img>`.
//!
//! The cdp-facing surface for `<video>`/`<audio>` landed in KYVELIX-W236A:
//! [`parse_playlist`] / [`parse_playlist_with_base`] (HLS playlists,
//! segments with resolved URLs / byte ranges / `#EXT-X-MAP`),
//! [`classify_segment`] (media vs non-media, for the ORB question),
//! [`can_play_type`] (HLS/MP4/WebM support answers) and the
//! [`element`] module (readyState / networkState / MediaError / event
//! model for the media element).
//!
//! The fMP4 segment layer landed in KYVELIX-W248A: [`video::fmp4`] parses
//! the ISO-BMFF box tree of a fragmented-MP4 segment (`ftyp`/`moov`/
//! `mdat`/`moof`/`traf`), classifies it as an init segment or a media
//! fragment ([`classify_media_segment`] / [`MediaSegmentKind`]), and
//! models the media range requests W234A left unmodelled
//! ([`ByteRange`] / [`ByteRangeSpec`] / [`ContentRange`],
//! [`Fmp4Segment::segment_ranges`]). No engine wiring yet — same staged
//! shape as the HLS parser.
//!
//! ## Font Loading API (KYVELIX-WKA17)
//!
//! [`fonts`] is the engine-side half of `document.fonts` / `FontFace`
//! (css-fonts-4 §3, readme §17.1 P0): [`fonts::FontFaceSet`] is the set state
//! machine (add/delete/has/clear/`check`/`load`/`ready`/events), [`fonts::FontFace`]
//! carries the full descriptor surface and its own load lifecycle, and
//! [`fonts::FontPolicy`] carries the no-render rule — extraction mode never
//! fetches a font unless the page explicitly asks (`FontFace.load()`,
//! `document.fonts.load()`, or an awaited `document.fonts.ready`), and then
//! only from the page's own `@font-face` sources, bounded in count and bytes.
//! Same split as [`element`]: plain values the CDP layer drives and serializes.

pub mod audio;
pub mod canplay;
pub mod canvas2d;
pub mod element;
pub mod fonts;
pub mod gl;
pub mod glsl;
pub mod image;
pub mod video;
pub mod mse {}
pub mod eme {}
pub mod codec {}
pub mod pipeline {}

pub use audio::{
    decode_audio_data, decode_wav, AudioBuffer, AudioBufferError, AudioDecodeError, AudioFormat,
};
pub use canplay::{can_play_type, CanPlayType};
pub use canvas2d::{Canvas2d, CanvasManager, CanvasOp, OpResult};
pub use element::{
    MediaElementState, MediaError, MediaErrorCode, MediaEvent, MediaStateRegistry, NetworkState,
    ReadyState, MAX_MEDIA_STATES,
};
pub use fonts::{
    font_format_supported, format_unicode_range, is_generic_family, parse_font_shorthand,
    parse_src_list, parse_unicode_range, CheckError, FontDisplay, FontEvent, FontFace,
    FontFaceDescriptor, FontFaceSet, FontFaceStatus, FontFetch, FontLoadError, FontLoadPlan,
    FontMode, FontPolicy, FontSetRegistry, FontSrc, LoadedState, SettleOutcome, UnicodeRange,
    FULL_UNICODE_RANGE, MAX_FONT_BATCH_BYTES, MAX_FONT_FACES, MAX_FONT_FACES_PER_BATCH,
    MAX_FONT_FAMILY_LEN, MAX_FONT_SETS, MAX_FONT_SOURCE_BYTES, MAX_FONT_UNICODE_RANGES,
    MAX_FONT_URL_LEN,
};
pub use image::{
    decode, dims_from_bytes, DecodeError, DecodedImage, ImageDimError, ImageDims, ImageFormat,
};
pub use video::{
    classify_media_segment, classify_media_segment_uri, classify_segment, classify_segment_bytes,
    classify_segment_uri, fourcc_string, is_fmp4_segment, is_hls_playlist, parse_fmp4, parse_hls,
    parse_playlist, parse_playlist_with_base, probe_video, probe_video_within, resolve_uri,
    scan_fmp4_boxes, ByteRange, ByteRangeSpec, ContentRange, Fmp4Box, Fmp4Error, Fmp4Fragment,
    Fmp4Segment, Fmp4Track, HlsError, HlsMap, HlsMasterPlaylist, HlsMediaPlaylist, HlsPlaylist,
    HlsSegment, HlsVariant, MediaSegmentKind, Playlist, SegmentKind, SegmentRanges, SegmentSource,
    VideoFormat, VideoMeta, VideoProbeError, MAX_FMP4_BYTES, MAX_HLS_BYTES,
};
