//! HLS (m3u8) playlist parsing — KYVELIX-W225A.
//!
//! The engine's `<video>` pipeline has no HLS support yet: the media
//! element is a stub (`crates/cdp/src/prelude.js`), and nothing fetches or
//! parses playlists. This module is the **media-owned half** of that gap —
//! a pure, allocation-bounded parser for RFC 8216 / draft-pantos playlists,
//! in the same staged style as [`super::probe_video`] (landed before any
//! engine wiring, no callers yet). It does NOT make `hls.html` pass: the
//! remaining blockers live in `crates/cdp` (media-element pipeline,
//! `canPlayType`, `loadeddata`/`playing`/`error` event semantics) and
//! `crates/net` (segment fetch + ORB). See the W225A report for the exact
//! split.
//!
//! ## What it parses
//!
//! ```text
//!  #EXTM3U
//!  #EXT-X-VERSION:3                 ─┐
//!  #EXT-X-TARGETDURATION:6           │  media playlist
//!  #EXT-X-MEDIA-SEQUENCE:0           │  (or master, when
//!  #EXT-X-PLAYLIST-TYPE:VOD          │   EXT-X-STREAM-INF is present)
//!  #EXTINF:6.042400,                 │
//!  test.ts                          ─┘
//!  #EXT-X-ENDLIST
//! ```
//!
//! * **Master playlists** — `#EXT-X-STREAM-INF` variants with bandwidth,
//!   average bandwidth, codecs and resolution; the URI on the following
//!   line.
//! * **Media playlists** — `#EXTINF` segments with duration/title,
//!   `#EXT-X-BYTERANGE`, `#EXT-X-DISCONTINUITY`, `#EXT-X-MAP` (fMP4 init
//!   segment), target duration, media sequence, playlist type, endlist.
//! * **URI resolution** — every URI is resolved against the caller-supplied
//!   base URL (RFC 3986 §5.2, including dot-segment removal), so callers
//!   always get absolute (or base-relative) URLs ready for the fetch layer.
//! * **Segment classification** — [`classify_segment`] buckets a segment URI
//!   into [`SegmentKind::Media`] / [`SegmentKind::NonMedia`] /
//!   [`SegmentKind::Unknown`] by file extension. This is the signal the ORB
//!   "is this segment media?" question needs; it is a heuristic, not a
//!   security boundary.
//!
//! ## Limits
//!
//! Every count and size read from the playlist is validated before use:
//! [`MAX_HLS_BYTES`] caps the input, [`MAX_LINES`]/[`MAX_LINE_BYTES`] cap
//! the line scan, [`MAX_SEGMENTS`]/[`MAX_VARIANTS`] cap the collections.
//! Nothing is allocated from an attacker-controlled count.
//!
//! ## Deliberately ignored tags
//!
//! `#EXT-X-KEY` (encryption — the engine has no CDM path for HLS),
//! `#EXT-X-MEDIA` (alternate renditions), `#EXT-X-SESSION-DATA`,
//! `#EXT-X-SESSION-KEY`, `#EXT-X-DEFINE`, `#EXT-X-START`,
//! `#EXT-X-INDEPENDENT-SEGMENTS`, `#EXT-X-DISCONTINUITY-SEQUENCE`,
//! `#EXT-X-PROGRAM-DATE-TIME`, `#EXT-X-I-FRAMES-ONLY`, and the LL-HLS
//! family (`#EXT-X-PART`, `#EXT-X-SERVER-CONTROL`, `#EXT-X-PRELOAD-HINT`,
//! `#EXT-X-RENDITION-REPORT`). Unknown `#EXT-X-*` tags are skipped for
//! forward compatibility; a malformed *known* tag is an error.

use thiserror::Error;

/// Largest playlist we will look at, in bytes. Real playlists are a few
/// KiB; 1 MiB is far beyond any legitimate VOD playlist and keeps a hostile
/// "playlist" off the allocation path.
pub const MAX_HLS_BYTES: usize = 1 << 20;

/// Budget: lines scanned in one playlist.
const MAX_LINES: usize = 1 << 16;
/// Budget: bytes in a single line.
const MAX_LINE_BYTES: usize = 16 * 1024;
/// Budget: segments in a media playlist.
const MAX_SEGMENTS: usize = 1 << 15;
/// Budget: variants in a master playlist.
const MAX_VARIANTS: usize = 1024;

/// Why a playlist could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HlsError {
    #[error("playlist too large: {detail}")]
    TooLarge { detail: String },
    #[error("not an HLS playlist: {detail}")]
    NotPlaylist { detail: String },
    #[error("invalid HLS playlist: {detail}")]
    Invalid { detail: String },
}

fn invalid(detail: impl Into<String>) -> HlsError {
    HlsError::Invalid {
        detail: detail.into(),
    }
}

/// What a segment URI looks like, by file extension. Heuristic only — the
/// ORB question "is this segment media?" is answered from the extension,
/// not from sniffed bytes (the segment body is never fetched here).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentKind {
    /// Known media container/codec extension (`.ts`, `.m4s`, `.mp4`, …).
    Media,
    /// Known non-media extension (`.json`, `.html`, `.png`, …).
    NonMedia,
    /// Anything else — the caller must decide (usually: treat as suspect).
    Unknown,
}

/// One `#EXTINF` segment in a media playlist.
#[derive(Debug, Clone, PartialEq)]
pub struct HlsSegment {
    /// Segment URI, resolved against the base URL passed to [`parse_hls`].
    pub uri: String,
    /// Segment duration in seconds (`#EXTINF` first field).
    pub duration: f64,
    /// Optional `#EXTINF` title (everything after the first comma).
    pub title: Option<String>,
    /// `#EXT-X-BYTERANGE` as `(length, offset)`; offset is `None` when the
    /// tag carries no `@offset` (the segment continues where the previous
    /// one ended).
    pub byte_range: Option<(u64, Option<u64>)>,
    /// `#EXT-X-DISCONTINUITY` preceded this segment.
    pub discontinuity: bool,
    /// Extension-based classification of the resolved URI.
    pub kind: SegmentKind,
}

/// One `#EXT-X-STREAM-INF` variant in a master playlist.
#[derive(Debug, Clone, PartialEq)]
pub struct HlsVariant {
    /// Variant playlist URI, resolved against the base URL.
    pub uri: String,
    /// `BANDWIDTH` (bits per second). Required by RFC 8216 §4.3.4.2.
    pub bandwidth: u64,
    /// `AVERAGE-BANDWIDTH`, when present.
    pub average_bandwidth: Option<u64>,
    /// `CODECS`, verbatim (e.g. `"mp4a.40.2, avc1.4d4015"`).
    pub codecs: Option<String>,
    /// `RESOLUTION` as `(width, height)`.
    pub resolution: Option<(u32, u32)>,
}

/// `#EXT-X-MAP` — the fMP4 initialization segment for a media playlist.
#[derive(Debug, Clone, PartialEq)]
pub struct HlsMap {
    /// Init-segment URI, resolved against the base URL.
    pub uri: String,
    /// Optional `BYTERANGE` as `(length, offset)`.
    pub byte_range: Option<(u64, Option<u64>)>,
}

/// A parsed media playlist (`#EXTINF` segments).
#[derive(Debug, Clone, PartialEq)]
pub struct HlsMediaPlaylist {
    /// `#EXT-X-VERSION`, when present.
    pub version: Option<u32>,
    /// `#EXT-X-TARGETDURATION` in seconds (fixtures use both `6` and `4.00`).
    pub target_duration: Option<f64>,
    /// `#EXT-X-MEDIA-SEQUENCE` (0 when absent).
    pub media_sequence: u64,
    /// `#EXT-X-PLAYLIST-TYPE` (`VOD` / `EVENT`), when present.
    pub playlist_type: Option<String>,
    /// `#EXT-X-ENDLIST` was present.
    pub endlist: bool,
    /// `#EXT-X-MAP` init segment, when present.
    pub init_map: Option<HlsMap>,
    /// Segments in playlist order.
    pub segments: Vec<HlsSegment>,
}

/// A parsed master playlist (`#EXT-X-STREAM-INF` variants).
#[derive(Debug, Clone, PartialEq)]
pub struct HlsMasterPlaylist {
    /// `#EXT-X-VERSION`, when present.
    pub version: Option<u32>,
    /// Variants in playlist order.
    pub variants: Vec<HlsVariant>,
}

/// A parsed playlist — master or media.
#[derive(Debug, Clone, PartialEq)]
pub enum HlsPlaylist {
    /// Master playlist (contains `#EXT-X-STREAM-INF`).
    Master(HlsMasterPlaylist),
    /// Media playlist (contains `#EXTINF` / `#EXT-X-TARGETDURATION`).
    Media(HlsMediaPlaylist),
}

/// Sniff whether `data` looks like an HLS playlist: an `#EXTM3U` magic
/// after an optional UTF-8 BOM and leading whitespace.
pub fn is_hls_playlist(data: &[u8]) -> bool {
    let data = strip_bom(data);
    let mut i = 0;
    while i < data.len() && matches!(data[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    data[i..].starts_with(b"#EXTM3U")
}

/// A parsed playlist — master or media. Alias of [`HlsPlaylist`]; the
/// cdp-facing name for the [`parse_playlist`] entry point.
pub type Playlist = HlsPlaylist;

/// Parse an HLS playlist without a base URL.
///
/// Relative URIs in the playlist are left as written; use
/// [`parse_playlist_with_base`] (or [`parse_hls`]) when the fetch URL is
/// known and URIs should be resolved against it.
pub fn parse_playlist(bytes: &[u8]) -> Result<Playlist, HlsError> {
    parse_hls(bytes, None)
}

/// Parse an HLS playlist, resolving relative URIs against `base_url`
/// (the URL the playlist was fetched from).
pub fn parse_playlist_with_base(bytes: &[u8], base_url: &str) -> Result<Playlist, HlsError> {
    parse_hls(bytes, Some(base_url))
}

/// Parse an HLS playlist.
///
/// `base_url` is the URL the playlist was fetched from; relative URIs in
/// the playlist are resolved against it (RFC 3986 §5.2). Pass `None` to
/// keep URIs verbatim.
pub fn parse_hls(data: &[u8], base_url: Option<&str>) -> Result<HlsPlaylist, HlsError> {
    if data.len() > MAX_HLS_BYTES {
        return Err(HlsError::TooLarge {
            detail: format!("{} bytes exceeds the {MAX_HLS_BYTES}-byte playlist limit", data.len()),
        });
    }
    let text = std::str::from_utf8(strip_bom(data))
        .map_err(|e| HlsError::NotPlaylist { detail: format!("not UTF-8: {e}") })?;

    let mut lines = text.lines();
    let first = lines.next().unwrap_or("").trim_end_matches('\r');
    if first.trim() != "#EXTM3U" {
        return Err(HlsError::NotPlaylist {
            detail: "missing #EXTM3U magic on the first line".into(),
        });
    }

    let mut version: Option<u32> = None;
    let mut target_duration: Option<f64> = None;
    let mut media_sequence: u64 = 0;
    let mut playlist_type: Option<String> = None;
    let mut endlist = false;
    let mut init_map: Option<HlsMap> = None;
    let mut segments: Vec<HlsSegment> = Vec::new();
    let mut variants: Vec<HlsVariant> = Vec::new();

    // Pending state carried across lines: an EXTINF/STREAM-INF tag applies
    // to the next URI line.
    let mut pending_extinf: Option<(f64, Option<String>)> = None;
    let mut pending_byte_range: Option<(u64, Option<u64>)> = None;
    let mut pending_discontinuity = false;
    let mut pending_stream_inf: Option<(u64, Option<u64>, Option<String>, Option<(u32, u32)>)> = None;

    let mut line_count = 0usize;
    for raw in lines {
        line_count += 1;
        if line_count > MAX_LINES {
            return Err(invalid(format!("more than {MAX_LINES} lines")));
        }
        let line = raw.trim_end_matches('\r');
        if line.len() > MAX_LINE_BYTES {
            return Err(invalid(format!("line exceeds {MAX_LINE_BYTES} bytes")));
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let attrs = parse_attribute_list(rest)?;
            let bandwidth = required_u64(&attrs, "BANDWIDTH")?;
            let average_bandwidth = optional_u64(&attrs, "AVERAGE-BANDWIDTH")?;
            let codecs = attr_get(&attrs, "CODECS").map(str::to_string);
            let resolution = match attr_get(&attrs, "RESOLUTION") {
                Some(v) => Some(parse_resolution(v)?),
                None => None,
            };
            if pending_stream_inf.is_some() {
                return Err(invalid("EXT-X-STREAM-INF not followed by a URI line"));
            }
            pending_stream_inf = Some((bandwidth, average_bandwidth, codecs, resolution));
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let (duration, title) = parse_extinf(rest)?;
            if pending_extinf.is_some() {
                return Err(invalid("EXTINF not followed by a URI line"));
            }
            pending_extinf = Some((duration, title));
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            pending_byte_range = Some(parse_byte_range(rest)?);
            continue;
        }
        if line == "#EXT-X-DISCONTINUITY" {
            pending_discontinuity = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            let attrs = parse_attribute_list(rest)?;
            let uri = attr_get(&attrs, "URI")
                .ok_or_else(|| invalid("EXT-X-MAP without URI"))?
                .to_string();
            let byte_range = match attr_get(&attrs, "BYTERANGE") {
                Some(v) => Some(parse_byte_range(v)?),
                None => None,
            };
            init_map = Some(HlsMap {
                uri: resolve(base_url, &uri),
                byte_range,
            });
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            target_duration = Some(
                rest.trim()
                    .parse::<f64>()
                    .map_err(|_| invalid(format!("bad EXT-X-TARGETDURATION {rest:?}")))?,
            );
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_sequence = rest
                .trim()
                .parse::<u64>()
                .map_err(|_| invalid(format!("bad EXT-X-MEDIA-SEQUENCE {rest:?}")))?;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-VERSION:") {
            version = Some(
                rest.trim()
                    .parse::<u32>()
                    .map_err(|_| invalid(format!("bad EXT-X-VERSION {rest:?}")))?,
            );
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-PLAYLIST-TYPE:") {
            playlist_type = Some(rest.trim().to_string());
            continue;
        }
        if line == "#EXT-X-ENDLIST" {
            endlist = true;
            continue;
        }
        if line.starts_with('#') {
            // Known-but-ignored or unknown tag: skip for forward compatibility.
            continue;
        }

        // A URI line: belongs to a pending STREAM-INF (master) or EXTINF
        // (media). Anything else is a malformed playlist.
        if let Some((bandwidth, average_bandwidth, codecs, resolution)) = pending_stream_inf.take() {
            if variants.len() >= MAX_VARIANTS {
                return Err(invalid(format!("more than {MAX_VARIANTS} variants")));
            }
            variants.push(HlsVariant {
                uri: resolve(base_url, line),
                bandwidth,
                average_bandwidth,
                codecs,
                resolution,
            });
            continue;
        }
        if let Some((duration, title)) = pending_extinf.take() {
            if segments.len() >= MAX_SEGMENTS {
                return Err(invalid(format!("more than {MAX_SEGMENTS} segments")));
            }
            let uri = resolve(base_url, line);
            let kind = classify_segment(uri.as_str());
            segments.push(HlsSegment {
                uri,
                duration,
                title,
                byte_range: pending_byte_range.take(),
                discontinuity: std::mem::take(&mut pending_discontinuity),
                kind,
            });
            continue;
        }
        return Err(invalid(format!(
            "URI line without preceding EXTINF/EXT-X-STREAM-INF: {line:?}"
        )));
    }

    if pending_stream_inf.is_some() {
        return Err(invalid("EXT-X-STREAM-INF not followed by a URI line"));
    }
    if pending_extinf.is_some() {
        return Err(invalid("EXTINF not followed by a URI line"));
    }
    if !variants.is_empty() && !segments.is_empty() {
        return Err(invalid("playlist mixes master (EXT-X-STREAM-INF) and media (EXTINF) tags"));
    }

    if !variants.is_empty() {
        return Ok(HlsPlaylist::Master(HlsMasterPlaylist { version, variants }));
    }
    Ok(HlsPlaylist::Media(HlsMediaPlaylist {
        version,
        target_duration,
        media_sequence,
        playlist_type,
        endlist,
        init_map,
        segments,
    }))
}

/// Source for [`classify_segment`]: either a URI string (extension
/// heuristic) or raw segment bytes (content sniffing). Implemented for
/// `str` and `[u8]`; pass either directly.
pub trait SegmentSource {
    /// Classify this source. See [`classify_segment`].
    fn classify(&self) -> SegmentKind;
}

impl SegmentSource for str {
    fn classify(&self) -> SegmentKind {
        classify_segment_uri(self)
    }
}

impl SegmentSource for [u8] {
    fn classify(&self) -> SegmentKind {
        classify_segment_bytes(self)
    }
}

/// Classify a segment as media / non-media / unknown.
///
/// Two call shapes, selected by the argument type:
///
/// * `classify_segment("https://cdn.example.com/seg.ts")` — extension
///   heuristic on the URI (what the ORB "is this segment media?" question
///   needs before the body is fetched).
/// * `classify_segment(bytes)` where `bytes: &[u8]` — content sniffing on
///   the fetched bytes (MPEG-TS/M2TS sync, ISO-BMFF boxes, EBML, MP3/ADTS,
///   Ogg, FLAC, RIFF/WAVE vs HTML/JSON/image/PDF/ZIP magic).
///
/// Both are heuristics, not security boundaries.
pub fn classify_segment<S: SegmentSource + ?Sized>(source: &S) -> SegmentKind {
    source.classify()
}

/// Extension-based classification of a segment URI. See [`classify_segment`].
pub fn classify_segment_uri(uri: &str) -> SegmentKind {
    // Strip query/fragment before looking at the extension.
    let path = uri.split(['?', '#']).next().unwrap_or(uri);
    let ext = match path.rsplit('/').next().and_then(|name| name.rsplit_once('.')) {
        Some((_, ext)) if !ext.is_empty() => ext.to_ascii_lowercase(),
        _ => return SegmentKind::Unknown,
    };
    const MEDIA: &[&str] = &[
        "ts", "m2ts", "mts", "m4s", "mp4", "m4a", "m4v", "aac", "adts", "mp3", "opus", "ogg",
        "oga", "flac", "wav", "webm", "mkv", "3gp", "3g2", "ismv", "ismt", "cmfv", "cmfa",
        "mpeg", "mpg", "mpv", "264", "265", "h264", "h265",
    ];
    const NON_MEDIA: &[&str] = &[
        "json", "html", "htm", "xhtml", "txt", "text", "xml", "js", "mjs", "css", "csv", "pdf",
        "png", "jpg", "jpeg", "gif", "svg", "webp", "bmp", "ico", "wasm", "woff", "woff2", "ttf",
        "otf", "zip", "gz",
    ];
    if MEDIA.contains(&ext.as_str()) {
        SegmentKind::Media
    } else if NON_MEDIA.contains(&ext.as_str()) {
        SegmentKind::NonMedia
    } else {
        SegmentKind::Unknown
    }
}

/// Content-sniffing classification of raw segment bytes. See
/// [`classify_segment`].
///
/// Recognizes the container/codec magics an HLS segment realistically
/// carries (MPEG-TS, ISO-BMFF/fMP4, WebM/Matroska, MP3, ADTS/AAC, Ogg,
/// FLAC, RIFF/WAVE) as [`SegmentKind::Media`], and the common non-media
/// payloads a hostile or misconfigured origin might serve (HTML/XML,
/// JSON, images, PDF, ZIP, WASM, gzip, an m3u8 playlist) as
/// [`SegmentKind::NonMedia`]. Anything else is [`SegmentKind::Unknown`].
pub fn classify_segment_bytes(bytes: &[u8]) -> SegmentKind {
    if bytes.is_empty() {
        return SegmentKind::Unknown;
    }

    // MPEG-TS: 0x47 sync byte at 0, and (when present) at 188/376. At
    // least one full 188-byte packet must be present — a bare 0x47 is
    // also the first byte of plain-text bodies ("GET …"), which are not
    // transport streams.
    if bytes.len() >= 188
        && bytes[0] == 0x47
        && (bytes.len() < 189 || bytes[188] == 0x47)
        && (bytes.len() < 377 || bytes[376] == 0x47)
    {
        return SegmentKind::Media;
    }
    // M2TS / BDAV (Blu-ray): 192-byte packets — a 4-byte timestamp then
    // the same 0x47 sync at 4/196/388.
    if bytes.len() >= 192
        && bytes[4] == 0x47
        && (bytes.len() < 197 || bytes[196] == 0x47)
        && (bytes.len() < 389 || bytes[388] == 0x47)
    {
        return SegmentKind::Media;
    }
    // ISO-BMFF (fMP4/MP4): 32-bit box size then a box type at offset 4.
    if bytes.len() >= 8 {
        if matches!(
            &bytes[4..8],
            b"ftyp" | b"styp" | b"moof" | b"moov" | b"sidx" | b"emsg" | b"mdat"
        ) {
            return SegmentKind::Media;
        }
    }
    // EBML (WebM / Matroska).
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return SegmentKind::Media;
    }
    // MP3: ID3v2 tag or an MPEG audio frame sync (0xFF Ex), which also
    // covers ADTS AAC (0xFFF1 / 0xFFF9).
    if bytes.starts_with(b"ID3") {
        return SegmentKind::Media;
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0 {
        return SegmentKind::Media;
    }
    // Ogg (Vorbis/Opus/Theora).
    if bytes.starts_with(b"OggS") {
        return SegmentKind::Media;
    }
    // FLAC.
    if bytes.starts_with(b"fLaC") {
        return SegmentKind::Media;
    }
    // RIFF container: WAVE/AVI are media; WEBP is an image.
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" {
        return match &bytes[8..12] {
            b"WAVE" | b"AVI " => SegmentKind::Media,
            b"WEBP" => SegmentKind::NonMedia,
            _ => SegmentKind::Unknown,
        };
    }

    // Non-media payloads. Strip a UTF-8 BOM and leading whitespace before
    // looking for text signatures.
    let text = strip_bom(bytes);
    let text = {
        let mut i = 0;
        while i < text.len() && matches!(text[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        &text[i..]
    };
    let starts_ci = |prefix: &[u8]| {
        text.len() >= prefix.len() && text[..prefix.len()].eq_ignore_ascii_case(prefix)
    };
    if starts_ci(b"<!doctype")
        || starts_ci(b"<html")
        || starts_ci(b"<head")
        || starts_ci(b"<body")
        || starts_ci(b"<?xml")
        || starts_ci(b"<script")
        || starts_ci(b"<!--")
    {
        return SegmentKind::NonMedia;
    }
    // A playlist is not a media segment.
    if text.starts_with(b"#EXTM3U") {
        return SegmentKind::NonMedia;
    }
    // JSON object/array.
    if matches!(text.first(), Some(b'{') | Some(b'[')) {
        return SegmentKind::NonMedia;
    }
    // Binary non-media magics.
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(&[0xFF, 0xD8, 0xFF])
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
        || bytes.starts_with(b"BM")
        || bytes.starts_with(b"%PDF")
        || bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"PK\x05\x06")
        || bytes.starts_with(b"PK\x07\x08")
        || bytes.starts_with(b"\0asm")
        || bytes.starts_with(&[0x1F, 0x8B])
    {
        return SegmentKind::NonMedia;
    }
    SegmentKind::Unknown
}

/// Resolve `uri` against `base` per RFC 3986 §5.2. Absolute URIs are
/// returned unchanged; scheme-relative URIs inherit the base scheme;
/// absolute paths replace the base path; relative paths merge with the
/// base directory. Dot segments (`.` / `..`) are removed. The base's query
/// and fragment are never inherited.
pub fn resolve_uri(base: &str, uri: &str) -> String {
    resolve(Some(base), uri)
}

fn resolve(base: Option<&str>, uri: &str) -> String {
    let uri = uri.trim();
    if uri.is_empty() {
        return base.unwrap_or("").to_string();
    }
    // Absolute URI (scheme:...) — return verbatim.
    if has_scheme(uri) {
        return uri.to_string();
    }
    let Some(base) = base else {
        return uri.to_string();
    };
    let Some(parsed) = ParsedBase::parse(base) else {
        return uri.to_string();
    };
    if let Some(rest) = uri.strip_prefix("//") {
        // Scheme-relative: inherit the base scheme; the authority runs to
        // the first '/', the remainder is a path to normalize.
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        return format!("{}://{}{}", parsed.scheme, authority, remove_dot_segments(path));
    }
    let (path_part, suffix) = split_query_fragment(uri);
    let merged = if let Some(abs) = path_part.strip_prefix('/') {
        format!("/{abs}")
    } else {
        let dir = match parsed.path.rfind('/') {
            Some(i) => &parsed.path[..=i],
            None => "/",
        };
        format!("{dir}{path_part}")
    };
    format!(
        "{}://{}{}{}",
        parsed.scheme,
        parsed.authority,
        remove_dot_segments(&merged),
        suffix
    )
}

/// True when `uri` starts with a scheme (`scheme:` per RFC 3986 §3.1).
fn has_scheme(uri: &str) -> bool {
    let mut chars = uri.char_indices();
    let Some((_, first)) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    for (i, c) in chars {
        if c == ':' {
            return i > 0;
        }
        if !(c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.') {
            return false;
        }
    }
    false
}

struct ParsedBase<'a> {
    scheme: &'a str,
    authority: &'a str,
    path: &'a str,
}

impl<'a> ParsedBase<'a> {
    fn parse(base: &'a str) -> Option<Self> {
        let scheme_end = base.find(':')?;
        let scheme = &base[..scheme_end];
        if scheme.is_empty()
            || !scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
        {
            return None;
        }
        let rest = &base[scheme_end + 1..];
        let rest = rest.strip_prefix("//")?;
        let path_start = rest.find('/').unwrap_or(rest.len());
        let authority = &rest[..path_start];
        let path = if path_start < rest.len() {
            let p = &rest[path_start..];
            // Drop any query/fragment on the base path.
            p.split(['?', '#']).next().unwrap_or(p)
        } else {
            "/"
        };
        Some(Self {
            scheme,
            authority,
            path,
        })
    }
}

/// Split off the `?query` / `#fragment` suffix, returning `(path, suffix)`.
fn split_query_fragment(uri: &str) -> (&str, &str) {
    match uri.find(['?', '#']) {
        Some(i) => (&uri[..i], &uri[i..]),
        None => (uri, ""),
    }
}

/// RFC 3986 §5.2.4 remove_dot_segments.
fn remove_dot_segments(path: &str) -> String {
    let mut input = path.to_string();
    let mut output = String::with_capacity(path.len());
    while !input.is_empty() {
        if let Some(rest) = input.strip_prefix("./") {
            input = rest.to_string();
        } else if let Some(rest) = input.strip_prefix("../") {
            input = rest.to_string();
            remove_last_segment(&mut output);
        } else if let Some(rest) = input.strip_prefix("/./") {
            input = format!("/{rest}");
        } else if input == "/." {
            input = "/".to_string();
        } else if let Some(rest) = input.strip_prefix("/../") {
            input = format!("/{rest}");
            remove_last_segment(&mut output);
        } else if input == "/.." {
            input = "/".to_string();
            remove_last_segment(&mut output);
        } else if input == "." || input == ".." {
            input.clear();
        } else {
            // Move the first path segment (including a leading '/') to output.
            let end = if let Some(stripped) = input.strip_prefix('/') {
                stripped.find('/').map(|i| i + 1).unwrap_or(input.len())
            } else {
                input.find('/').unwrap_or(input.len())
            };
            output.push_str(&input[..end]);
            input = input[end..].to_string();
        }
    }
    output
}

/// Drop the last segment (and its preceding '/') from `output`.
fn remove_last_segment(output: &mut String) {
    match output.rfind('/') {
        Some(i) => output.truncate(i),
        None => output.clear(),
    }
}

fn strip_bom(data: &[u8]) -> &[u8] {
    data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(data)
}

/// Parse an `#EXTINF` payload: `duration[,title]`. The title may itself
/// contain commas; only the first comma separates.
fn parse_extinf(rest: &str) -> Result<(f64, Option<String>), HlsError> {
    let (dur, title) = match rest.split_once(',') {
        Some((d, t)) => (d.trim(), Some(t.trim().to_string())),
        None => (rest.trim(), None),
    };
    let duration = dur
        .parse::<f64>()
        .map_err(|_| invalid(format!("bad EXTINF duration {dur:?}")))?;
    if !duration.is_finite() || duration < 0.0 {
        return Err(invalid(format!("implausible EXTINF duration {dur:?}")));
    }
    Ok((duration, title.filter(|t| !t.is_empty())))
}

/// Parse `#EXT-X-BYTERANGE` / `BYTERANGE` attribute: `length[@offset]`.
fn parse_byte_range(rest: &str) -> Result<(u64, Option<u64>), HlsError> {
    let rest = rest.trim();
    let (len, offset) = match rest.split_once('@') {
        Some((l, o)) => (
            l.trim()
                .parse::<u64>()
                .map_err(|_| invalid(format!("bad BYTERANGE length {l:?}")))?,
            Some(
                o.trim()
                    .parse::<u64>()
                    .map_err(|_| invalid(format!("bad BYTERANGE offset {o:?}")))?,
            ),
        ),
        None => (
            rest.parse::<u64>()
                .map_err(|_| invalid(format!("bad BYTERANGE {rest:?}")))?,
            None,
        ),
    };
    Ok((len, offset))
}

/// Parse an RFC 8216 §4.2 attribute list: comma-separated `KEY=VALUE`,
/// where a quoted-string value may contain commas.
fn parse_attribute_list(rest: &str) -> Result<Vec<(String, String)>, HlsError> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut parts: Vec<String> = Vec::new();
    for c in rest.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                cur.push(c);
            }
            ',' if !in_quotes => {
                parts.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    if in_quotes {
        return Err(invalid("unterminated quoted-string in attribute list"));
    }
    parts.push(cur);
    for part in parts {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((key, value)) = part.split_once('=') else {
            return Err(invalid(format!("attribute without '=': {part:?}")));
        };
        let key = key.trim().to_ascii_uppercase();
        let mut value = value.trim().to_string();
        if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
            value = value[1..value.len() - 1].to_string();
        }
        out.push((key, value));
    }
    Ok(out)
}

fn attr_get<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn required_u64(attrs: &[(String, String)], key: &str) -> Result<u64, HlsError> {
    attr_get(attrs, key)
        .ok_or_else(|| invalid(format!("missing required attribute {key}")))?
        .parse::<u64>()
        .map_err(|_| invalid(format!("bad {key} value")))
}

fn optional_u64(attrs: &[(String, String)], key: &str) -> Result<Option<u64>, HlsError> {
    match attr_get(attrs, key) {
        None => Ok(None),
        Some(v) => v
            .parse::<u64>()
            .map(Some)
            .map_err(|_| invalid(format!("bad {key} value {v:?}"))),
    }
}

fn parse_resolution(v: &str) -> Result<(u32, u32), HlsError> {
    let (w, h) = v
        .split_once('x')
        .ok_or_else(|| invalid(format!("bad RESOLUTION {v:?}")))?;
    let w = w.trim().parse::<u32>().map_err(|_| invalid(format!("bad RESOLUTION width {w:?}")))?;
    let h = h.trim().parse::<u32>().map_err(|_| invalid(format!("bad RESOLUTION height {h:?}")))?;
    Ok((w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIMPLE_MEDIA: &str = "#EXTM3U\n\
         #EXT-X-VERSION:3\n\
         #EXT-X-TARGETDURATION:6\n\
         #EXT-X-MEDIA-SEQUENCE:0\n\
         #EXT-X-PLAYLIST-TYPE:VOD\n\
         #EXTINF:6.042400,\n\
         test.ts\n\
         #EXT-X-ENDLIST\n";

    const MASTER: &str = "#EXTM3U\n\
         #EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH=200000,CODECS=\"mp4a.40.2, avc1.4d4015\"\n\
         http://example.com/hls/media.m3u8\n";

    #[test]
    fn parses_simple_media_playlist() {
        let pl = parse_hls(SIMPLE_MEDIA.as_bytes(), None).unwrap();
        let HlsPlaylist::Media(m) = pl else {
            panic!("expected media playlist, got {pl:?}");
        };
        assert_eq!(m.version, Some(3));
        assert_eq!(m.target_duration, Some(6.0));
        assert_eq!(m.media_sequence, 0);
        assert_eq!(m.playlist_type.as_deref(), Some("VOD"));
        assert!(m.endlist);
        assert_eq!(m.segments.len(), 1);
        let seg = &m.segments[0];
        assert_eq!(seg.uri, "test.ts");
        assert!((seg.duration - 6.0424).abs() < 1e-9);
        assert_eq!(seg.title, None);
        assert_eq!(seg.kind, SegmentKind::Media);
        assert_eq!(seg.byte_range, None);
        assert!(!seg.discontinuity);
    }

    #[test]
    fn resolves_relative_segment_against_base() {
        let pl = parse_hls(SIMPLE_MEDIA.as_bytes(), Some("https://cdn.example.com/a/b/top.m3u8")).unwrap();
        let HlsPlaylist::Media(m) = pl else { panic!() };
        assert_eq!(m.segments[0].uri, "https://cdn.example.com/a/b/test.ts");
    }

    #[test]
    fn parses_master_playlist_with_quoted_codecs() {
        let pl = parse_hls(MASTER.as_bytes(), Some("https://example.com/hls/top.m3u8")).unwrap();
        let HlsPlaylist::Master(m) = pl else {
            panic!("expected master playlist, got {pl:?}");
        };
        assert_eq!(m.variants.len(), 1);
        let v = &m.variants[0];
        assert_eq!(v.uri, "http://example.com/hls/media.m3u8");
        assert_eq!(v.bandwidth, 200_000);
        assert_eq!(v.average_bandwidth, None);
        assert_eq!(v.codecs.as_deref(), Some("mp4a.40.2, avc1.4d4015"));
        assert_eq!(v.resolution, None);
    }

    #[test]
    fn master_variant_uri_resolves_relative() {
        let src = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nsub/media.m3u8\n";
        let pl = parse_hls(src.as_bytes(), Some("https://example.com/a/b/top.m3u8")).unwrap();
        let HlsPlaylist::Master(m) = pl else { panic!() };
        assert_eq!(m.variants[0].uri, "https://example.com/a/b/sub/media.m3u8");
    }

    #[test]
    fn absolute_segment_uri_is_kept() {
        let src = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.00,\nhttp://other.example.com/x/test.ts\n#EXT-X-ENDLIST\n";
        let pl = parse_hls(src.as_bytes(), Some("https://example.com/a/top.m3u8")).unwrap();
        let HlsPlaylist::Media(m) = pl else { panic!() };
        assert_eq!(m.segments[0].uri, "http://other.example.com/x/test.ts");
    }

    #[test]
    fn non_media_segment_is_classified() {
        let src = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.00,\ndata.json\n#EXT-X-ENDLIST\n";
        let pl = parse_hls(src.as_bytes(), Some("https://example.com/top.m3u8")).unwrap();
        let HlsPlaylist::Media(m) = pl else { panic!() };
        assert_eq!(m.segments[0].kind, SegmentKind::NonMedia);
    }

    #[test]
    fn unknown_extension_is_unknown() {
        assert_eq!(classify_segment("https://x/seg.weirdext"), SegmentKind::Unknown);
        assert_eq!(classify_segment("https://x/noext"), SegmentKind::Unknown);
        assert_eq!(classify_segment("https://x/seg.ts?foo=bar"), SegmentKind::Media);
        assert_eq!(classify_segment("https://x/seg.TS"), SegmentKind::Media);
        assert_eq!(classify_segment("https://x/seg.m4s#frag"), SegmentKind::Media);
    }

#[test]
    fn segment_bytes_sniffing_covers_transport_streams() {
        // One full 188-byte packet.
        let mut ts = vec![0u8; 188];
        ts[0] = 0x47;
        assert_eq!(classify_segment_bytes(&ts), SegmentKind::Media);
        // M2TS / BDAV: 192-byte packets, sync at 4/196.
        let mut m2ts = vec![0u8; 384];
        m2ts[4] = 0x47;
        m2ts[196] = 0x47;
        assert_eq!(classify_segment_bytes(&m2ts), SegmentKind::Media);
        // A bare 0x47 ('G') is plain text, not a transport stream.
        assert_eq!(classify_segment_bytes(b"G"), SegmentKind::Unknown);
        assert_eq!(classify_segment_bytes(b"GET /seg.ts"), SegmentKind::Unknown);
    }

    #[test]
    fn extinf_title_may_contain_commas() {
        let src = "#EXTM3U\n#EXTINF:4.0,title, with, commas\na.ts\n";
        let pl = parse_hls(src.as_bytes(), None).unwrap();
        let HlsPlaylist::Media(m) = pl else { panic!() };
        assert_eq!(m.segments[0].title.as_deref(), Some("title, with, commas"));
    }

    #[test]
    fn byte_range_and_discontinuity_are_captured() {
        let src = "#EXTM3U\n\
                   #EXT-X-TARGETDURATION:6\n\
                   #EXT-X-DISCONTINUITY\n\
                   #EXTINF:6.0,\n\
                   #EXT-X-BYTERANGE:1000@500\n\
                   a.ts\n\
                   #EXTINF:6.0,\n\
                   #EXT-X-BYTERANGE:500\n\
                   b.ts\n";
        let pl = parse_hls(src.as_bytes(), None).unwrap();
        let HlsPlaylist::Media(m) = pl else { panic!() };
        assert!(m.segments[0].discontinuity);
        assert_eq!(m.segments[0].byte_range, Some((1000, Some(500))));
        assert!(!m.segments[1].discontinuity);
        assert_eq!(m.segments[1].byte_range, Some((500, None)));
    }

    #[test]
    fn crlf_and_bom_are_tolerated() {
        let src = b"\xEF\xBB\xBF#EXTM3U\r\n#EXT-X-TARGETDURATION:4\r\n#EXTINF:4.0,\r\na.ts\r\n";
        let pl = parse_hls(src, None).unwrap();
        let HlsPlaylist::Media(m) = pl else { panic!() };
        assert_eq!(m.segments.len(), 1);
        assert_eq!(m.segments[0].uri, "a.ts");
    }

    #[test]
    fn float_target_duration_is_accepted() {
        // The WPT fixtures use `#EXT-X-TARGETDURATION:4.00`.
        let src = "#EXTM3U\n#EXT-X-TARGETDURATION:4.00\n#EXTINF:4.0,\na.ts\n";
        let pl = parse_hls(src.as_bytes(), None).unwrap();
        let HlsPlaylist::Media(m) = pl else { panic!() };
        assert_eq!(m.target_duration, Some(4.0));
    }

    #[test]
    fn missing_extm3u_is_not_a_playlist() {
        let err = parse_hls(b"#EXT-X-TARGETDURATION:4\n", None).unwrap_err();
        assert!(matches!(err, HlsError::NotPlaylist { .. }));
        assert!(!is_hls_playlist(b"#EXT-X-TARGETDURATION:4\n"));
        assert!(is_hls_playlist(b"\xef\xbb\xbf#EXTM3U\n"));
        assert!(is_hls_playlist(b"  \n#EXTM3U\n"));
    }

    #[test]
    fn oversized_input_is_rejected() {
        let big = vec![b'#'; MAX_HLS_BYTES + 1];
        let err = parse_hls(&big, None).unwrap_err();
        assert!(matches!(err, HlsError::TooLarge { .. }));
    }

    #[test]
    fn mixed_master_and_media_tags_are_rejected() {
        let src = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\na.m3u8\n#EXTINF:4.0,\nb.ts\n";
        let err = parse_hls(src.as_bytes(), None).unwrap_err();
        assert!(matches!(err, HlsError::Invalid { .. }));
    }

    #[test]
    fn uri_line_without_pending_tag_is_rejected() {
        let src = "#EXTM3U\n#EXT-X-TARGETDURATION:4\nstray.ts\n";
        let err = parse_hls(src.as_bytes(), None).unwrap_err();
        assert!(matches!(err, HlsError::Invalid { .. }));
    }

    #[test]
    fn dangling_extinf_is_rejected() {
        let src = "#EXTM3U\n#EXTINF:4.0,\n";
        let err = parse_hls(src.as_bytes(), None).unwrap_err();
        assert!(matches!(err, HlsError::Invalid { .. }));
    }

    #[test]
    fn variant_without_bandwidth_is_rejected() {
        let src = "#EXTM3U\n#EXT-X-STREAM-INF:CODECS=\"avc1.4d4015\"\na.m3u8\n";
        let err = parse_hls(src.as_bytes(), None).unwrap_err();
        assert!(matches!(err, HlsError::Invalid { .. }));
    }

    #[test]
    fn resolution_is_parsed() {
        let src = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000,RESOLUTION=1280x720\na.m3u8\n";
        let pl = parse_hls(src.as_bytes(), None).unwrap();
        let HlsPlaylist::Master(m) = pl else { panic!() };
        assert_eq!(m.variants[0].resolution, Some((1280, 720)));
    }

    #[test]
    fn ext_x_map_is_captured() {
        let src = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720@0\"\n#EXTINF:4.0,\na.m4s\n";
        let pl = parse_hls(src.as_bytes(), Some("https://x/dir/top.m3u8")).unwrap();
        let HlsPlaylist::Media(m) = pl else { panic!() };
        let map = m.init_map.expect("init map");
        assert_eq!(map.uri, "https://x/dir/init.mp4");
        assert_eq!(map.byte_range, Some((720, Some(0))));
    }

    #[test]
    fn unknown_tags_are_skipped() {
        let src = "#EXTM3U\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-START:TIME-OFFSET=1.5\n#EXT-X-FOO:bar\n#EXTINF:4.0,\na.ts\n";
        let pl = parse_hls(src.as_bytes(), None).unwrap();
        let HlsPlaylist::Media(m) = pl else { panic!() };
        assert_eq!(m.segments.len(), 1);
    }

    #[test]
    fn empty_media_playlist_is_valid() {
        let src = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-ENDLIST\n";
        let pl = parse_hls(src.as_bytes(), None).unwrap();
        let HlsPlaylist::Media(m) = pl else { panic!() };
        assert!(m.segments.is_empty());
        assert!(m.endlist);
    }

    #[test]
    fn resolve_uri_cases() {
        let base = "https://ex.com/dir/sub/top.m3u8?x=1#frag";
        assert_eq!(resolve_uri(base, "seg.ts"), "https://ex.com/dir/sub/seg.ts");
        assert_eq!(resolve_uri(base, "/abs/seg.ts"), "https://ex.com/abs/seg.ts");
        assert_eq!(resolve_uri(base, "https://other.com/s.ts"), "https://other.com/s.ts");
        assert_eq!(resolve_uri(base, "//cdn.com/s.ts"), "https://cdn.com/s.ts");
        assert_eq!(resolve_uri(base, "../up.ts"), "https://ex.com/dir/up.ts");
        assert_eq!(resolve_uri(base, "./dot.ts"), "https://ex.com/dir/sub/dot.ts");
        assert_eq!(resolve_uri(base, "a/./b/../c.ts"), "https://ex.com/dir/sub/a/c.ts");
        assert_eq!(resolve_uri(base, "seg.ts?y=2"), "https://ex.com/dir/sub/seg.ts?y=2");
        assert_eq!(resolve_uri("https://ex.com/top.m3u8", "../../above.ts"), "https://ex.com/above.ts");
        assert_eq!(resolve_uri("https://ex.com/", ".."), "https://ex.com/");
    }

    #[test]
    fn wpt_fixture_media_playlist_parses() {
        // Byte-for-byte the shape of third_party/wpt/fetch/orb/resources/hls-same-origin-segment.m3u8
        let src = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:6.042400,\ntest.ts\n#EXT-X-ENDLIST\n";
        let pl = parse_hls(src.as_bytes(), Some("https://wpt.test/fetch/orb/resources/hls-same-origin-segment.m3u8")).unwrap();
        let HlsPlaylist::Media(m) = pl else { panic!() };
        assert_eq!(m.segments[0].uri, "https://wpt.test/fetch/orb/resources/test.ts");
        assert_eq!(m.segments[0].kind, SegmentKind::Media);
    }

    #[test]
    fn wpt_fixture_master_playlist_parses() {
        // Shape of hls-nested-top-media-same-segment-same.sub.m3u8 (template vars resolved).
        let src = "#EXTM3U\n#EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH=200000,CODECS=\"mp4a.40.2, avc1.4d4015\"\nhttp://wpt.test/fetch/orb/resources/hls-nested-media-segment-same-origin.sub.m3u8\n";
        let pl = parse_hls(src.as_bytes(), Some("https://wpt.test/fetch/orb/resources/top.m3u8")).unwrap();
        let HlsPlaylist::Master(m) = pl else { panic!() };
        assert_eq!(m.variants[0].bandwidth, 200_000);
        assert_eq!(m.variants[0].uri, "http://wpt.test/fetch/orb/resources/hls-nested-media-segment-same-origin.sub.m3u8");
    }
}
