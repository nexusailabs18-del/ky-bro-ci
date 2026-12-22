//! WebM / Matroska (EBML) container probe — geometry, duration and codec
//! from element headers only (KYVELIX-W174A).
//!
//! Reads exactly the elements `HTMLVideoElement` metadata needs:
//!
//! ```text
//!  EBML (0x1A45DFA3)
//!   └─ DocType (0x4282)          → must be "webm" / "matroska"
//!  Segment (0x18538067)
//!   ├─ Info (0x1549A966)
//!   │   ├─ TimestampScale (0x2AD7B1)  → nanoseconds per tick (default 1e6)
//!   │   └─ Duration (0x4489)          → float, in ticks
//!   └─ Tracks (0x1654AE6B)
//!       └─ TrackEntry (0xAE)          → first entry carrying Video
//!           ├─ Video (0xE0)
//!           │   ├─ PixelWidth  (0xB0)
//!           │   └─ PixelHeight (0xBA)
//!           └─ CodecID (0x86)         → "V_VP8" / "V_VP9" / "V_AV1" / …
//! ```
//!
//! Element IDs and data sizes are EBML variable-length integers: the
//! leading-zero count of the first octet picks the width, IDs keep the
//! marker bit, sizes mask it off, and an all-ones size means "unknown"
//! (streaming) — such an element runs to the end of its parent. Everything
//! else (`Cluster`, `SeekHead`, `Cues`, `Tags`, …) is skipped by size, so
//! no block data is ever walked. Each scan level carries its own element
//! budget and every size is bounds-checked before use, so a corrupt or
//! hostile file fails with a typed error instead of looping or allocating.

use super::{check_dimensions, invalid, truncated, unsupported, VideoMeta, VideoProbeError};

/// EBML header element.
const ID_EBML: u64 = 0x1A45_DFA3;
/// EBML `DocType` (the schema name: `webm`, `matroska`, …).
const ID_DOCTYPE: u64 = 0x4282;
/// Segment — the root of the EBML body.
const ID_SEGMENT: u64 = 0x1853_8067;
/// Segment `Info`.
const ID_INFO: u64 = 0x1549_A966;
/// `TimestampScale` — nanoseconds per Segment tick.
const ID_TIMECODESCALE: u64 = 0x2AD7_B1;
/// `Duration` — float, expressed in Segment ticks.
const ID_DURATION: u64 = 0x4489;
/// `Tracks`.
const ID_TRACKS: u64 = 0x1654_AE6B;
/// `TrackEntry`.
const ID_TRACK_ENTRY: u64 = 0xAE;
/// `Video` (inside a `TrackEntry`).
const ID_VIDEO: u64 = 0xE0;
/// `PixelWidth` (inside `Video`).
const ID_PIXEL_WIDTH: u64 = 0xB0;
/// `PixelHeight` (inside `Video`).
const ID_PIXEL_HEIGHT: u64 = 0xBA;
/// `CodecID` (inside a `TrackEntry`).
const ID_CODEC_ID: u64 = 0x86;

/// Default `TimestampScale` when the `Info` element omits it: 1,000,000 ns
/// = 1 ms per tick (RFC 8794 / Matroska default).
const DEFAULT_TIMECODESCALE: u64 = 1_000_000;

/// Budget: top-level elements scanned before giving up.
const MAX_TOP_ELEMENTS: usize = 4096;
/// Budget: children scanned inside `Segment` (a long video has many
/// `Cluster`s, so this is deliberately generous).
const MAX_SEGMENT_CHILDREN: usize = 1 << 20;
/// Budget: children scanned inside `Info` / `Tracks` / `TrackEntry` /
/// `Video`.
const MAX_TRACK_CHILDREN: usize = 4096;

/// One EBML element header: its ID, its payload slice, and the offset the
/// next sibling starts at.
struct Element<'a> {
    id: u64,
    payload: &'a [u8],
    next: usize,
}

/// Probe an EBML stream (WebM or Matroska) for its video metadata.
pub fn probe_webm(data: &[u8]) -> Result<VideoMeta, VideoProbeError> {
    // The EBML header must be the first element of the document.
    let header = read_element(data, 0, data.len())?
        .ok_or_else(|| truncated("WebM", "EBML stream ends before its header"))?;
    if header.id != ID_EBML {
        return Err(invalid("WebM", "first element is not the EBML header"));
    }

    // DocType decides whether we understand the schema at all.
    let mut doctype_ok = false;
    let mut pos = 0usize;
    let mut count = 0usize;
    while let Some(el) = read_element(header.payload, pos, header.payload.len())? {
        count += 1;
        if count > MAX_TRACK_CHILDREN {
            return Err(invalid("WebM", "too many elements in the EBML header"));
        }
        if el.id == ID_DOCTYPE {
            let doctype = read_string(el.payload);
            if doctype == "webm" || doctype == "matroska" {
                doctype_ok = true;
            }
        }
        pos = el.next;
    }
    if !doctype_ok {
        return Err(unsupported(
            "WebM",
            "EBML DocType is not webm or matroska",
        ));
    }

    // Scan the body for the Segment root element.
    let mut pos = header.next;
    let mut count = 0usize;
    while let Some(el) = read_element(data, pos, data.len())? {
        count += 1;
        if count > MAX_TOP_ELEMENTS {
            return Err(invalid("WebM", "too many top-level elements"));
        }
        if el.id == ID_SEGMENT {
            return parse_segment(el.payload);
        }
        pos = el.next;
    }
    Err(unsupported("WebM", "no Segment element found"))
}

/// `Segment`: `Info` supplies the duration, `Tracks` the video geometry.
fn parse_segment(segment: &[u8]) -> Result<VideoMeta, VideoProbeError> {
    let mut timescale = DEFAULT_TIMECODESCALE;
    let mut duration: Option<f64> = None;
    let mut video: Option<(u32, u32, String)> = None;

    let mut pos = 0usize;
    let mut count = 0usize;
    while let Some(el) = read_element(segment, pos, segment.len())? {
        count += 1;
        if count > MAX_SEGMENT_CHILDREN {
            return Err(invalid("WebM", "too many elements in Segment"));
        }
        match el.id {
            ID_INFO => parse_info(el.payload, &mut timescale, &mut duration)?,
            // Only the first Tracks element matters; later ones do not occur.
            ID_TRACKS if video.is_none() => parse_tracks(el.payload, &mut video)?,
            _ => {}
        }
        pos = el.next;
        // Both halves found: stop before walking any Cluster payload.
        if video.is_some() && duration.is_some() {
            break;
        }
    }

    let (width, height, codec) =
        video.ok_or_else(|| unsupported("WebM", "no video track in Segment"))?;
    check_dimensions(width, height)?;

    // Duration is in Segment ticks; ticks are TimestampScale nanoseconds.
    let duration = match duration {
        Some(ticks) => ticks * timescale as f64 / 1e9,
        // No Duration element: the length is unknown (live/streaming),
        // which HTMLMediaElement.duration reports as Infinity.
        None => f64::INFINITY,
    };

    Ok(VideoMeta::new(
        width,
        height,
        duration,
        codec,
        super::VideoFormat::WebM,
    ))
}

/// `Info`: `TimestampScale` + `Duration`.
fn parse_info(
    info: &[u8],
    timescale: &mut u64,
    duration: &mut Option<f64>,
) -> Result<(), VideoProbeError> {
    let mut pos = 0usize;
    let mut count = 0usize;
    while let Some(el) = read_element(info, pos, info.len())? {
        count += 1;
        if count > MAX_TRACK_CHILDREN {
            return Err(invalid("WebM", "too many elements in Info"));
        }
        match el.id {
            ID_TIMECODESCALE => {
                let scale = read_uint(el.payload)?;
                if scale == 0 {
                    return Err(invalid("WebM", "TimestampScale is zero"));
                }
                *timescale = scale;
            }
            ID_DURATION => {
                let ticks = read_float(el.payload)?;
                if !ticks.is_finite() || ticks < 0.0 {
                    return Err(invalid("WebM", "Duration is negative or not finite"));
                }
                *duration = Some(ticks);
            }
            _ => {}
        }
        pos = el.next;
    }
    Ok(())
}

/// `Tracks`: the first `TrackEntry` carrying a `Video` element wins.
fn parse_tracks(
    tracks: &[u8],
    video: &mut Option<(u32, u32, String)>,
) -> Result<(), VideoProbeError> {
    let mut pos = 0usize;
    let mut count = 0usize;
    while let Some(el) = read_element(tracks, pos, tracks.len())? {
        count += 1;
        if count > MAX_TRACK_CHILDREN {
            return Err(invalid("WebM", "too many TrackEntry elements"));
        }
        if el.id == ID_TRACK_ENTRY {
            if let Some(entry) = parse_track_entry(el.payload)? {
                if video.is_none() {
                    *video = Some(entry);
                }
            }
        }
        pos = el.next;
    }
    Ok(())
}

/// One `TrackEntry` → `(width, height, codec)`, or `None` when the entry
/// carries no `Video` element (an audio/subtitle track).
fn parse_track_entry(entry: &[u8]) -> Result<Option<(u32, u32, String)>, VideoProbeError> {
    let mut width = 0u32;
    let mut height = 0u32;
    let mut codec: Option<String> = None;

    let mut pos = 0usize;
    let mut count = 0usize;
    while let Some(el) = read_element(entry, pos, entry.len())? {
        count += 1;
        if count > MAX_TRACK_CHILDREN {
            return Err(invalid("WebM", "too many elements in TrackEntry"));
        }
        match el.id {
            ID_VIDEO => parse_video(el.payload, &mut width, &mut height)?,
            ID_CODEC_ID => codec = Some(read_string(el.payload)),
            _ => {}
        }
        pos = el.next;
    }

    if width == 0 || height == 0 {
        return Ok(None);
    }
    Ok(Some((
        width,
        height,
        codec.unwrap_or_else(|| "unknown".to_string()),
    )))
}

/// `Video`: `PixelWidth` + `PixelHeight`.
fn parse_video(
    video: &[u8],
    width: &mut u32,
    height: &mut u32,
) -> Result<(), VideoProbeError> {
    let mut pos = 0usize;
    let mut count = 0usize;
    while let Some(el) = read_element(video, pos, video.len())? {
        count += 1;
        if count > MAX_TRACK_CHILDREN {
            return Err(invalid("WebM", "too many elements in Video"));
        }
        match el.id {
            ID_PIXEL_WIDTH => *width = narrow_uint(el.payload, "PixelWidth")?,
            ID_PIXEL_HEIGHT => *height = narrow_uint(el.payload, "PixelHeight")?,
            _ => {}
        }
        pos = el.next;
    }
    Ok(())
}

/// Read the element header at `pos`, bounded by `limit` (the end of the
/// enclosing element, or the end of the data at top level).
///
/// Returns `None` at a clean end. A size of all-ones ("unknown") makes the
/// element run to `limit`; any other size that would pass `limit` is a
/// typed error, never a wrap or an allocation.
fn read_element(
    data: &[u8],
    pos: usize,
    limit: usize,
) -> Result<Option<Element<'_>>, VideoProbeError> {
    if pos >= limit {
        return Ok(None);
    }
    let (id, id_len) = read_vint(data, pos, true)?;
    let size_pos = pos + id_len;
    if size_pos >= limit {
        return Err(truncated("WebM", "element ID without a data size"));
    }
    let (size, size_len) = read_vint(data, size_pos, false)?;
    let payload_start = size_pos + size_len;
    if payload_start > limit {
        return Err(truncated("WebM", "element header extends past its parent"));
    }

    let (payload_end, next) = if is_unknown_size(size, size_len) {
        (limit, limit)
    } else {
        let end = payload_start
            .checked_add(
                usize::try_from(size)
                    .map_err(|_| invalid("WebM", "element size exceeds the address space"))?,
            )
            .ok_or_else(|| invalid("WebM", "element size overflows the offset"))?;
        if end > limit {
            return Err(truncated("WebM", "element extends past its parent"));
        }
        (end, end)
    };

    Ok(Some(Element {
        id,
        payload: &data[payload_start..payload_end],
        next,
    }))
}

/// Read one EBML variable-length integer at `pos`.
///
/// The width is the leading-zero count of the first octet plus one. IDs
/// keep the marker bit; data sizes mask it off. Returns `(value, width)`.
fn read_vint(data: &[u8], pos: usize, is_id: bool) -> Result<(u64, usize), VideoProbeError> {
    if pos >= data.len() {
        return Err(truncated("WebM", "variable-size integer past end of data"));
    }
    let first = data[pos];
    if first == 0 {
        // An all-zero first octet has no marker bit: not a valid vint.
        return Err(invalid("WebM", "variable-size integer starts with 0x00"));
    }
    let len = first.leading_zeros() as usize + 1;
    if pos + len > data.len() {
        return Err(truncated("WebM", "variable-size integer truncated"));
    }
    let mask = if len >= 8 { 0u8 } else { 0xFFu8 >> len };
    let mut value = if is_id {
        u64::from(first)
    } else {
        u64::from(first & mask)
    };
    for &byte in &data[pos + 1..pos + len] {
        value = (value << 8) | u64::from(byte);
    }
    Ok((value, len))
}

/// An all-ones data size is the EBML "unknown size" marker (RFC 8794
/// §6.2): the element runs to the end of its parent.
fn is_unknown_size(value: u64, len: usize) -> bool {
    value == (1u64 << (7 * len)) - 1
}

/// Read an unsigned integer element (big-endian, 0–8 octets; zero-length
/// means 0) and narrow it to `u32`.
fn narrow_uint(b: &[u8], what: &str) -> Result<u32, VideoProbeError> {
    let value = read_uint(b)?;
    u32::try_from(value).map_err(|_| invalid("WebM", format!("{what} exceeds 32 bits")))
}

/// Read an unsigned integer element: big-endian, 0–8 octets, zero-length
/// meaning 0 (RFC 8794 §7.2).
fn read_uint(b: &[u8]) -> Result<u64, VideoProbeError> {
    if b.is_empty() {
        return Ok(0);
    }
    if b.len() > 8 {
        return Err(invalid("WebM", "unsigned integer longer than 8 octets"));
    }
    let mut value = 0u64;
    for &byte in b {
        value = (value << 8) | u64::from(byte);
    }
    Ok(value)
}

/// Read a float element: 0, 4 or 8 octets, big-endian IEEE-754
/// (RFC 8794 §7.3).
fn read_float(b: &[u8]) -> Result<f64, VideoProbeError> {
    match b.len() {
        0 => Ok(0.0),
        4 => Ok(f64::from(f32::from_be_bytes([b[0], b[1], b[2], b[3]]))),
        8 => Ok(f64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ])),
        n => Err(invalid(
            "WebM",
            format!("float of {n} octets is not 0, 4 or 8"),
        )),
    }
}

/// Read a string element: ASCII/UTF-8, NUL-terminated if the writer padded
/// it (RFC 8794 §13).
fn read_string(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::VideoFormat;

    // ---- hand-built WebM vectors ----------------------------------------

    /// Encode an EBML element ID as its canonical (shortest) vint. The IDs
    /// above are the spec's on-the-wire values, marker bit included.
    ///
    /// An N-octet ID has N-1 leading zero bits before its marker, so the
    /// marker sits at bit 7N: the octet count is ceil(highest_bit / 7).
    fn id_bytes(id: u64) -> Vec<u8> {
        let highest = 63 - id.leading_zeros() as usize;
        let len = (highest + 6) / 7;
        id.to_be_bytes()[8 - len..].to_vec()
    }

    /// Encode a payload length as the shortest legal size vint (never the
    /// all-ones "unknown" encoding).
    fn size_vint(len: usize) -> Vec<u8> {
        for width in 1..=8usize {
            let max = (1u64 << (7 * width)) - 1;
            if (len as u64) < max {
                let raw = len as u64 | (1u64 << (7 * width));
                return raw.to_be_bytes()[8 - width..].to_vec();
            }
        }
        unreachable!("payload length exceeds the EBML size vint range")
    }

    /// Wrap `payload` in an EBML element with the given ID.
    fn ebml(id: u64, payload: &[u8]) -> Vec<u8> {
        let mut v = id_bytes(id);
        v.extend_from_slice(&size_vint(payload.len()));
        v.extend_from_slice(payload);
        v
    }

    /// Minimal big-endian unsigned integer encoding (at least one octet).
    fn uint(value: u64) -> Vec<u8> {
        let bytes = value.to_be_bytes();
        let first = bytes.iter().position(|&b| b != 0).unwrap_or(7);
        bytes[first..].to_vec()
    }

    /// The reference vector: 640×480, 10 s, V_VP9.
    fn webm_vector() -> Vec<u8> {
        let video = {
            let mut v = ebml(ID_PIXEL_WIDTH, &uint(640));
            v.extend_from_slice(&ebml(ID_PIXEL_HEIGHT, &uint(480)));
            v
        };
        let track_entry = {
            let mut t = ebml(ID_CODEC_ID, b"V_VP9");
            t.extend_from_slice(&ebml(ID_VIDEO, &video));
            t
        };
        let tracks = ebml(ID_TRACKS, &ebml(ID_TRACK_ENTRY, &track_entry));
        let mut info_body = ebml(ID_TIMECODESCALE, &uint(1_000_000));
            // 10 s = 10_000 ticks at the default 1 ms TimestampScale.
        info_body.extend_from_slice(&ebml(ID_DURATION, &10_000.0f64.to_be_bytes()));
        let info = ebml(ID_INFO, &info_body);
        let mut segment_body = info;
        segment_body.extend_from_slice(&tracks);
        let segment = ebml(ID_SEGMENT, &segment_body);
        let header = ebml(ID_EBML, &ebml(ID_DOCTYPE, b"webm"));
        let mut out = header;
        out.extend_from_slice(&segment);
        out
    }

    // ---- tests -----------------------------------------------------------

    /// A minimal video `TrackEntry` (640x360, V_VP9) for vectors that only
    /// exercise `Info` parsing but still need a video track to succeed.
    fn video_tracks() -> Vec<u8> {
        let video = {
            let mut v = ebml(ID_PIXEL_WIDTH, &uint(640));
            v.extend_from_slice(&ebml(ID_PIXEL_HEIGHT, &uint(360)));
            v
        };
        let track_entry = {
            let mut t = ebml(ID_CODEC_ID, b"V_VP9");
            t.extend_from_slice(&ebml(ID_VIDEO, &video));
            t
        };
        ebml(ID_TRACKS, &ebml(ID_TRACK_ENTRY, &track_entry))
    }


    #[test]
    fn minimal_webm_probes_exact_metadata() {
        let meta = probe_webm(&webm_vector()).unwrap();
        assert_eq!(meta.width, 640);
        assert_eq!(meta.height, 480);
        assert_eq!(meta.duration, 10.0);
        assert_eq!(meta.codec, "V_VP9");
        assert_eq!(meta.format, VideoFormat::WebM);
    }

    #[test]
    fn float32_duration_is_supported() {
        let mut info_body = ebml(ID_TIMECODESCALE, &uint(1_000_000));
            // 2.5 s = 2500 ticks at a 1 ms scale, stored as a 32-bit float.
        info_body.extend_from_slice(&ebml(ID_DURATION, &2500.0f32.to_be_bytes()));
        let info = ebml(ID_INFO, &info_body);
        let mut segment_body = info;
        segment_body.extend_from_slice(&video_tracks());
        let segment = ebml(ID_SEGMENT, &segment_body);
        let mut data = ebml(ID_EBML, &ebml(ID_DOCTYPE, b"webm"));
        data.extend_from_slice(&segment);
        let meta = probe_webm(&data).unwrap();
        assert_eq!(meta.duration, 2.5);
    }

    #[test]
    fn custom_timecode_scale_scales_duration() {
        // 500_000 ns per tick → Duration 20_000 ticks = 10 s.
        let mut info_body = ebml(ID_TIMECODESCALE, &uint(500_000));

        info_body.extend_from_slice(&ebml(ID_DURATION, &20_000.0f64.to_be_bytes()));
        let info = ebml(ID_INFO, &info_body);
        let mut segment_body = info;
        segment_body.extend_from_slice(&video_tracks());
        let segment = ebml(ID_SEGMENT, &segment_body);
        let mut data = ebml(ID_EBML, &ebml(ID_DOCTYPE, b"webm"));
        data.extend_from_slice(&segment);
        let meta = probe_webm(&data).unwrap();
        assert_eq!(meta.duration, 10.0);
    }

    #[test]
    fn default_timecode_scale_when_info_omits_it() {
        // No TimestampScale → the 1_000_000 ns default; 10_000 ticks = 10 s.
        let info = ebml(ID_INFO, &ebml(ID_DURATION, &10_000.0f64.to_be_bytes()));
        let mut segment_body = info;
        segment_body.extend_from_slice(&video_tracks());
        let segment = ebml(ID_SEGMENT, &segment_body);
        let mut data = ebml(ID_EBML, &ebml(ID_DOCTYPE, b"webm"));
        data.extend_from_slice(&segment);
        let meta = probe_webm(&data).unwrap();
        assert_eq!(meta.duration, 10.0);
    }

    #[test]
    fn missing_duration_is_infinity() {
        let video = {
            let mut v = ebml(ID_PIXEL_WIDTH, &uint(320));
            v.extend_from_slice(&ebml(ID_PIXEL_HEIGHT, &uint(240)));
            v
        };
        let track_entry = {
            let mut t = ebml(ID_CODEC_ID, b"V_VP8");
            t.extend_from_slice(&ebml(ID_VIDEO, &video));
            t
        };
        let segment = ebml(ID_SEGMENT, &ebml(ID_TRACKS, &ebml(ID_TRACK_ENTRY, &track_entry)));
        let mut data = ebml(ID_EBML, &ebml(ID_DOCTYPE, b"webm"));
        data.extend_from_slice(&segment);
        let meta = probe_webm(&data).unwrap();
        assert!(meta.duration.is_infinite());
        assert_eq!(meta.codec, "V_VP8");
    }

    #[test]
    fn unknown_sized_segment_is_supported() {
        // Streaming writers emit a Segment with an all-ones size.
        let mut data = ebml(ID_EBML, &ebml(ID_DOCTYPE, b"webm"));
        data.extend_from_slice(&id_bytes(ID_SEGMENT));
        data.extend_from_slice(&[0xFF]); // 1-octet all-ones size = unknown
        let inner = {
        let mut info_body = ebml(ID_TIMECODESCALE, &uint(1_000_000));
                // 3 s = 3000 ticks at the default 1 ms scale.
        info_body.extend_from_slice(&ebml(ID_DURATION, &3000.0f64.to_be_bytes()));
        let info = ebml(ID_INFO, &info_body);
            let video = {
                let mut v = ebml(ID_PIXEL_WIDTH, &uint(1280));
                v.extend_from_slice(&ebml(ID_PIXEL_HEIGHT, &uint(720)));
                v
            };
            let track_entry = {
                let mut t = ebml(ID_CODEC_ID, b"V_AV1");
                t.extend_from_slice(&ebml(ID_VIDEO, &video));
                t
            };
            let mut s = info;
            s.extend_from_slice(&ebml(ID_TRACKS, &ebml(ID_TRACK_ENTRY, &track_entry)));
            s
        };
        data.extend_from_slice(&inner);
        let meta = probe_webm(&data).unwrap();
        assert_eq!((meta.width, meta.height), (1280, 720));
        assert_eq!(meta.duration, 3.0);
        assert_eq!(meta.codec, "V_AV1");
    }

    #[test]
    fn clusters_before_tracks_are_skipped() {
        // A (weird but legal) Cluster ahead of Info/Tracks must be skipped
        // by size, not walked.
        let cluster = {
            let mut c = ebml(0xE7, &uint(0)); // Cluster/Timestamp
            c.extend_from_slice(&ebml(0xA3, &[0x00; 8])); // Cluster/SimpleBlock
            c
        };
        let video = {
            let mut v = ebml(ID_PIXEL_WIDTH, &uint(640));
            v.extend_from_slice(&ebml(ID_PIXEL_HEIGHT, &uint(360)));
            v
        };
        let track_entry = {
            let mut t = ebml(ID_CODEC_ID, b"V_VP9");
            t.extend_from_slice(&ebml(ID_VIDEO, &video));
            t
        };
        let mut info_body = ebml(ID_TIMECODESCALE, &uint(1_000_000));
            // 1 s = 1000 ticks at the default 1 ms scale.
        info_body.extend_from_slice(&ebml(ID_DURATION, &1000.0f64.to_be_bytes()));
        let info = ebml(ID_INFO, &info_body);
        let mut segment_body = cluster;
        segment_body.extend_from_slice(&info);
        segment_body.extend_from_slice(&ebml(ID_TRACKS, &ebml(ID_TRACK_ENTRY, &track_entry)));
        let segment = ebml(ID_SEGMENT, &segment_body);
        let mut data = ebml(ID_EBML, &ebml(ID_DOCTYPE, b"webm"));
        data.extend_from_slice(&segment);
        let meta = probe_webm(&data).unwrap();
        assert_eq!((meta.width, meta.height), (640, 360));
    }

    #[test]
    fn audio_only_track_is_unsupported() {
        // A TrackEntry with no Video element (audio) yields no metadata.
        let track_entry = ebml(ID_CODEC_ID, b"A_OPUS");
        let segment = ebml(ID_SEGMENT, &ebml(ID_TRACKS, &ebml(ID_TRACK_ENTRY, &track_entry)));
        let mut data = ebml(ID_EBML, &ebml(ID_DOCTYPE, b"webm"));
        data.extend_from_slice(&segment);
        let err = probe_webm(&data).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Unsupported { .. }),
            "expected Unsupported, got {err:?}"
        );
    }

    #[test]
    fn video_track_is_selected_after_audio_track() {
        let audio_entry = ebml(ID_CODEC_ID, b"A_OPUS");
        let video = {
            let mut v = ebml(ID_PIXEL_WIDTH, &uint(854));
            v.extend_from_slice(&ebml(ID_PIXEL_HEIGHT, &uint(480)));
            v
        };
        let video_entry = {
            let mut t = ebml(ID_CODEC_ID, b"V_VP9");
            t.extend_from_slice(&ebml(ID_VIDEO, &video));
            t
        };
        let tracks = {
            let mut t = ebml(ID_TRACK_ENTRY, &audio_entry);
            t.extend_from_slice(&ebml(ID_TRACK_ENTRY, &video_entry));
            t
        };
        let segment = ebml(ID_SEGMENT, &ebml(ID_TRACKS, &tracks));
        let mut data = ebml(ID_EBML, &ebml(ID_DOCTYPE, b"webm"));
        data.extend_from_slice(&segment);
        let meta = probe_webm(&data).unwrap();
        assert_eq!((meta.width, meta.height), (854, 480));
        assert_eq!(meta.codec, "V_VP9");
    }

    #[test]
    fn matroska_doctype_is_accepted() {
        let mut data = ebml(ID_EBML, &ebml(ID_DOCTYPE, b"matroska"));
        data.extend_from_slice(&webm_vector()[ebml(ID_EBML, &ebml(ID_DOCTYPE, b"webm")).len()..]);
        let meta = probe_webm(&data).unwrap();
        assert_eq!((meta.width, meta.height), (640, 480));
    }

    #[test]
    fn unknown_doctype_is_unsupported() {
        let data = ebml(ID_EBML, &ebml(ID_DOCTYPE, b"not-a-video"));
        let err = probe_webm(&data).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Unsupported { .. }),
            "expected Unsupported, got {err:?}"
        );
    }

    #[test]
    fn missing_segment_is_unsupported() {
        let data = ebml(ID_EBML, &ebml(ID_DOCTYPE, b"webm"));
        let err = probe_webm(&data).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Unsupported { .. }),
            "expected Unsupported, got {err:?}"
        );
    }

    #[test]
    fn first_element_must_be_the_ebml_header() {
        // A Segment first (no EBML header) is not a valid EBML document.
        let data = ebml(ID_SEGMENT, &[]);
        let err = probe_webm(&data).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Invalid { .. }),
            "expected Invalid, got {err:?}"
        );
    }

    #[test]
    fn truncated_element_is_truncated_error() {
        let full = webm_vector();
        // Cut the file inside the Segment payload.
        let cut = &full[..full.len() - 16];
        let err = probe_webm(cut).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Truncated { .. }),
            "expected Truncated, got {err:?}"
        );
    }

    #[test]
    fn element_past_parent_is_truncated_error() {
        let mut data = webm_vector();
        // Inflate the Segment size so it claims more than the file holds.
        let seg_at = data
            .windows(4)
            .position(|w| w == id_bytes(ID_SEGMENT))
            .expect("Segment in vector");
        // The size is a vint, not a fixed int: the vector's Segment payload
        // is under 127 bytes, so its size is a single octet. Claim 126
        // bytes — more than the 42 the file actually holds.
        let size_at = seg_at + 4;
        assert!(
            data[size_at] & 0x80 != 0,
            "expected a 1-octet size vint, got {:#04x}",
            data[size_at]
        );
        data[size_at] = 0xFE;
        let err = probe_webm(&data).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Truncated { .. }),
            "expected Truncated, got {err:?}"
        );
    }

    #[test]
    fn zero_first_vint_octet_is_invalid() {
        let mut data = webm_vector();
        // Overwrite the Segment ID's first octet with 0x00 (no marker bit).
        let seg_at = data
            .windows(4)
            .position(|w| w == id_bytes(ID_SEGMENT))
            .expect("Segment in vector");
        data[seg_at] = 0x00;
        let err = probe_webm(&data).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Invalid { .. }),
            "expected Invalid, got {err:?}"
        );
    }

    #[test]
    fn zero_timecode_scale_is_invalid() {
        let mut info_body = ebml(ID_TIMECODESCALE, &uint(0));

        info_body.extend_from_slice(&ebml(ID_DURATION, &1000.0f64.to_be_bytes()));
        let info = ebml(ID_INFO, &info_body);
        let mut segment_body = info;
        segment_body.extend_from_slice(&video_tracks());
        let segment = ebml(ID_SEGMENT, &segment_body);
        let mut data = ebml(ID_EBML, &ebml(ID_DOCTYPE, b"webm"));
        data.extend_from_slice(&segment);
        let err = probe_webm(&data).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Invalid { .. }),
            "expected Invalid, got {err:?}"
        );
    }

    #[test]
    fn implausible_pixel_dimensions_are_invalid() {
        // PixelWidth = 2^30: a legal uint, but no real video is that wide.
        let video = {
            let mut v = ebml(ID_PIXEL_WIDTH, &uint(1 << 30));
            v.extend_from_slice(&ebml(ID_PIXEL_HEIGHT, &uint(480)));
            v
        };
        let track_entry = {
            let mut t = ebml(ID_CODEC_ID, b"V_VP9");
            t.extend_from_slice(&ebml(ID_VIDEO, &video));
            t
        };
        let segment = ebml(ID_SEGMENT, &ebml(ID_TRACKS, &ebml(ID_TRACK_ENTRY, &track_entry)));
        let mut data = ebml(ID_EBML, &ebml(ID_DOCTYPE, b"webm"));
        data.extend_from_slice(&segment);
        let err = probe_webm(&data).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Invalid { .. }),
            "expected Invalid, got {err:?}"
        );
    }

    #[test]
    fn pixel_width_over_32_bits_is_invalid() {
        // A 40-bit PixelWidth cannot narrow to u32.
        let video = {
            let mut v = ebml(ID_PIXEL_WIDTH, &uint(1 << 40));
            v.extend_from_slice(&ebml(ID_PIXEL_HEIGHT, &uint(480)));
            v
        };
        let track_entry = {
            let mut t = ebml(ID_CODEC_ID, b"V_VP9");
            t.extend_from_slice(&ebml(ID_VIDEO, &video));
            t
        };
        let segment = ebml(ID_SEGMENT, &ebml(ID_TRACKS, &ebml(ID_TRACK_ENTRY, &track_entry)));
        let mut data = ebml(ID_EBML, &ebml(ID_DOCTYPE, b"webm"));
        data.extend_from_slice(&segment);
        let err = probe_webm(&data).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Invalid { .. }),
            "expected Invalid, got {err:?}"
        );
    }

    #[test]
    fn bad_float_length_is_invalid() {
        let mut info_body = ebml(ID_TIMECODESCALE, &uint(1_000_000));
        info_body.extend_from_slice(&ebml(ID_DURATION, &[0u8; 5])); // not 0/4/8
        let info = ebml(ID_INFO, &info_body);
        let mut segment_body = info;
        segment_body.extend_from_slice(&video_tracks());
        let segment = ebml(ID_SEGMENT, &segment_body);
        let mut data = ebml(ID_EBML, &ebml(ID_DOCTYPE, b"webm"));
        data.extend_from_slice(&segment);
        let err = probe_webm(&data).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Invalid { .. }),
            "expected Invalid, got {err:?}"
        );
    }

    #[test]
    fn vint_encoding_round_trips() {
        // Size vints: shortest legal encoding, marker included.
        assert_eq!(size_vint(0), vec![0x80]);
        assert_eq!(size_vint(1), vec![0x81]);
        assert_eq!(size_vint(127), vec![0x40, 0x7F]); // 127 needs 2 octets
        assert_eq!(size_vint(200), vec![0x40, 0xC8]);
        // ID vints: the spec's on-the-wire values.
        assert_eq!(id_bytes(ID_EBML), vec![0x1A, 0x45, 0xDF, 0xA3]);
        assert_eq!(id_bytes(ID_DOCTYPE), vec![0x42, 0x82]);
        assert_eq!(id_bytes(ID_TIMECODESCALE), vec![0x2A, 0xD7, 0xB1]);
        assert_eq!(id_bytes(ID_DURATION), vec![0x44, 0x89]);
        assert_eq!(id_bytes(ID_TRACK_ENTRY), vec![0xAE]);
        assert_eq!(id_bytes(ID_CODEC_ID), vec![0x86]);
    }

    #[test]
    fn vint_reader_matches_the_encoder() {
        for len in [0usize, 1, 5, 126, 127, 200, 16_383, 16_384] {
            let encoded = size_vint(len);
            let (value, width) = read_vint(&encoded, 0, false).unwrap();
            assert_eq!(value, len as u64, "len {len}");
            assert_eq!(width, encoded.len(), "len {len}");
        }
        for id in [
            ID_EBML,
            ID_DOCTYPE,
            ID_SEGMENT,
            ID_INFO,
            ID_TIMECODESCALE,
            ID_DURATION,
            ID_TRACKS,
            ID_TRACK_ENTRY,
            ID_VIDEO,
            ID_PIXEL_WIDTH,
            ID_PIXEL_HEIGHT,
            ID_CODEC_ID,
        ] {
            let encoded = id_bytes(id);
            let (value, width) = read_vint(&encoded, 0, true).unwrap();
            assert_eq!(value, id, "id {id:#x}");
            assert_eq!(width, encoded.len(), "id {id:#x}");
        }
    }
}