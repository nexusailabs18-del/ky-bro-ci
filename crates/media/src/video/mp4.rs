//! MP4 / ISO-BMFF container probe — geometry, duration and codec from box
//! headers only (KYVELIX-W174A).
//!
//! Reads exactly the boxes `HTMLVideoElement` metadata needs and nothing
//! else:
//!
//! ```text
//!  ftyp
//!  moov
//!   ├─ mvhd   → timescale + duration            (movie duration, seconds)
//!   └─ trak   (first track whose mdia/hdlr handler is `vide`)
//!       ├─ tkhd  → width/height (16.16 fixed point)
//!       └─ mdia
//!           ├─ hdlr → handler type (`vide` selects the video track)
//!           └─ minf/stbl/stsd → sample-entry fourcc (codec)
//! ```
//!
//! `moov` is located by scanning top-level boxes, so files with `mdat`
//! (or `free`/`skip`) ahead of `moov` probe fine. No sample data, chunk
//! offsets or edit lists are touched — this is a header probe, not a
//! demuxer. Every box size is validated against the bytes present before
//! use, and each scan level carries its own element budget, so a corrupt or
//! hostile file fails with a typed error instead of looping or allocating.

use super::{check_dimensions, invalid, truncated, unsupported, VideoMeta, VideoProbeError};

/// Budget: top-level boxes scanned before giving up (a long video can have
/// many `moof`/`sidx` boxes, but never this many).
const MAX_TOP_BOXES: usize = 4096;
/// Budget: children scanned inside `moov`.
const MAX_MOOV_CHILDREN: usize = 512;
/// Budget: children scanned inside `trak` / `mdia` / `minf` / `stbl`.
const MAX_TRACK_CHILDREN: usize = 256;

/// One `trak` box, reduced to the fields the probe needs.
struct TrakInfo {
    width: u32,
    height: u32,
    /// `stsd` first sample-entry fourcc, when present.
    codec: Option<[u8; 4]>,
    /// `mdia/hdlr` handler type was `vide`.
    is_video: bool,
}

/// Probe an ISO-BMFF stream for its video metadata.
pub fn probe_mp4(data: &[u8]) -> Result<VideoMeta, VideoProbeError> {
    let mut pos = 0usize;
    let mut boxes = 0usize;
    while pos + 8 <= data.len() {
        boxes += 1;
        if boxes > MAX_TOP_BOXES {
            return Err(invalid("MP4", "too many top-level boxes"));
        }
        let Some((typ, payload, next)) = read_box(data, pos)? else {
            break;
        };
        if &typ == b"moov" {
            return parse_moov(payload);
        }
        pos = next;
    }
    Err(unsupported("MP4", "no moov box found"))
}

/// Parse `moov` into full metadata: `mvhd` supplies the duration, the first
/// video `trak` supplies geometry + codec.
fn parse_moov(moov: &[u8]) -> Result<VideoMeta, VideoProbeError> {
    let mut timescale: Option<u32> = None;
    let mut duration_units: Option<MovieDuration> = None;
    let mut video: Option<TrakInfo> = None;
    let mut fallback: Option<TrakInfo> = None;

    let mut pos = 0usize;
    let mut boxes = 0usize;
    while pos + 8 <= moov.len() {
        boxes += 1;
        if boxes > MAX_MOOV_CHILDREN {
            return Err(invalid("MP4", "too many boxes in moov"));
        }
        let Some((typ, payload, next)) = read_box(moov, pos)? else {
            break;
        };
        match &typ {
            b"mvhd" => {
                let (ts, du) = parse_mvhd(payload)?;
                timescale = Some(ts);
                duration_units = Some(du);
            }
            b"trak" => {
                if let Some(trak) = parse_trak(payload)? {
                    if trak.is_video && video.is_none() {
                        video = Some(trak);
                    } else if fallback.is_none() && trak.width > 0 && trak.height > 0 {
                        // No `vide` handler anywhere: fall back to the first
                        // track that at least carries display geometry.
                        fallback = Some(trak);
                    }
                }
            }
            _ => {}
        }
        pos = next;
    }

    let trak = video
        .or(fallback)
        .ok_or_else(|| unsupported("MP4", "no video track in moov"))?;
    check_dimensions(trak.width, trak.height)?;

    // Duration: movie timescale + duration. An all-ones duration is the
    // ISO-BMFF "unknown" marker (live/streaming) → Infinity, matching what
    // HTMLMediaElement.duration reports for an unknown-length resource.
    let duration = match (timescale, duration_units) {
        (Some(0), _) => return Err(invalid("MP4", "mvhd timescale is zero")),
        (Some(ts), Some(du)) => {
            if du.unknown {
                f64::INFINITY
            } else {
                du.units as f64 / f64::from(ts)
            }
        }
        // mvhd is mandatory in moov; if a muxer omitted it the duration is
        // simply unknown, which is not fatal for geometry probing.
        _ => f64::INFINITY,
    };

    let codec = trak
        .codec
        .map(|c| String::from_utf8_lossy(&c).into_owned())
        .unwrap_or_else(|| "unknown".to_string());

    Ok(VideoMeta::new(
        trak.width,
        trak.height,
        duration,
        codec,
        super::VideoFormat::Mp4,
    ))
}

/// `mvhd` duration: the raw unit count plus whether the container marked it
/// "unknown" (all-ones — the ISO-BMFF live/streaming convention).
pub(crate) struct MovieDuration {
    pub(crate) units: u64,
    pub(crate) unknown: bool,
}

/// `mvhd`: version 0 → 32-bit duration, version 1 → 64-bit duration.
/// Returns (timescale, duration-in-timescale-units).
pub(crate) fn parse_mvhd(b: &[u8]) -> Result<(u32, MovieDuration), VideoProbeError> {
    if b.len() < 4 {
        return Err(truncated("MP4", "mvhd shorter than its version/flags"));
    }
    match b[0] {
        0 => {
            if b.len() < 20 {
                return Err(truncated("MP4", "mvhd v0 shorter than 20 bytes"));
            }
            let timescale = u32::from_be_bytes([b[12], b[13], b[14], b[15]]);
            let units = u32::from_be_bytes([b[16], b[17], b[18], b[19]]);
            Ok((
                timescale,
                MovieDuration {
                    units: u64::from(units),
                    unknown: units == u32::MAX,
                },
            ))
        }
        1 => {
            if b.len() < 32 {
                return Err(truncated("MP4", "mvhd v1 shorter than 32 bytes"));
            }
            let timescale = u32::from_be_bytes([b[20], b[21], b[22], b[23]]);
            let units = u64::from_be_bytes([
                b[24], b[25], b[26], b[27], b[28], b[29], b[30], b[31],
            ]);
            Ok((
                timescale,
                MovieDuration {
                    unknown: units == u64::MAX,
                    units,
                },
            ))
        }
        v => Err(invalid("MP4", format!("unsupported mvhd version {v}"))),
    }
}

/// `tkhd`: version 0 → 32-bit duration, version 1 → 64-bit duration.
/// Width/height are 16.16 fixed point at the tail of the box.
fn parse_tkhd(b: &[u8]) -> Result<(u32, u32), VideoProbeError> {
    if b.len() < 4 {
        return Err(truncated("MP4", "tkhd shorter than its version/flags"));
    }
    let (width_off, height_off) = match b[0] {
        0 => {
            if b.len() < 84 {
                return Err(truncated("MP4", "tkhd v0 shorter than 84 bytes"));
            }
            (76usize, 80usize)
        }
        1 => {
            if b.len() < 96 {
                return Err(truncated("MP4", "tkhd v1 shorter than 96 bytes"));
            }
            (88usize, 92usize)
        }
        v => return Err(invalid("MP4", format!("unsupported tkhd version {v}"))),
    };
    let width = u32::from_be_bytes([
        b[width_off],
        b[width_off + 1],
        b[width_off + 2],
        b[width_off + 3],
    ]) >> 16;
    let height = u32::from_be_bytes([
        b[height_off],
        b[height_off + 1],
        b[height_off + 2],
        b[height_off + 3],
    ]) >> 16;
    Ok((width, height))
}

/// `stsd`: the first sample entry's box type is the codec fourcc
/// (`avc1`, `hvc1`, `av01`, `vp09`, `mp4a`, …).
fn parse_stsd(b: &[u8]) -> Result<Option<[u8; 4]>, VideoProbeError> {
    // version/flags (4) + entry_count (4), then the first entry.
    if b.len() < 8 {
        return Err(truncated("MP4", "stsd shorter than its entry count"));
    }
    if b.len() < 16 {
        // Header only, no entries at all.
        return Ok(None);
    }
    let entry_size = u32::from_be_bytes([b[8], b[9], b[10], b[11]]) as usize;
    if entry_size < 8 {
        return Err(invalid("MP4", "stsd entry smaller than its header"));
    }
    if 8 + entry_size > b.len() {
        return Err(truncated("MP4", "stsd entry extends past the box"));
    }
    Ok(Some([b[12], b[13], b[14], b[15]]))
}

/// Parse one `trak`: `tkhd` geometry, `mdia/hdlr` handler type, and
/// `mdia/minf/stbl/stsd` codec. Returns `None` for a box that carries
/// neither (e.g. a `tref`-only stub).
fn parse_trak(trak: &[u8]) -> Result<Option<TrakInfo>, VideoProbeError> {
    let mut info = TrakInfo {
        width: 0,
        height: 0,
        codec: None,
        is_video: false,
    };
    let mut have_tkhd = false;

    let mut pos = 0usize;
    let mut boxes = 0usize;
    while pos + 8 <= trak.len() {
        boxes += 1;
        if boxes > MAX_TRACK_CHILDREN {
            return Err(invalid("MP4", "too many boxes in trak"));
        }
        let Some((typ, payload, next)) = read_box(trak, pos)? else {
            break;
        };
        match &typ {
            b"tkhd" => {
                let (w, h) = parse_tkhd(payload)?;
                info.width = w;
                info.height = h;
                have_tkhd = true;
            }
            b"mdia" => parse_mdia(payload, &mut info)?,
            _ => {}
        }
        pos = next;
    }

    if !have_tkhd && info.codec.is_none() {
        return Ok(None);
    }
    Ok(Some(info))
}

/// `mdia`: `hdlr` (handler type) + `minf` → `stbl` → `stsd`.
fn parse_mdia(mdia: &[u8], info: &mut TrakInfo) -> Result<(), VideoProbeError> {
    let mut pos = 0usize;
    let mut boxes = 0usize;
    while pos + 8 <= mdia.len() {
        boxes += 1;
        if boxes > MAX_TRACK_CHILDREN {
            return Err(invalid("MP4", "too many boxes in mdia"));
        }
        let Some((typ, payload, next)) = read_box(mdia, pos)? else {
            break;
        };
        match &typ {
            b"hdlr" => {
                // version/flags (4) + pre_defined (4) + handler_type (4).
                if payload.len() < 12 {
                    return Err(truncated("MP4", "hdlr shorter than 12 bytes"));
                }
                if &payload[8..12] == b"vide" {
                    info.is_video = true;
                }
            }
            b"minf" => parse_minf(payload, info)?,
            _ => {}
        }
        pos = next;
    }
    Ok(())
}

/// `minf` → `stbl` → `stsd`.
fn parse_minf(minf: &[u8], info: &mut TrakInfo) -> Result<(), VideoProbeError> {
    let mut pos = 0usize;
    let mut boxes = 0usize;
    while pos + 8 <= minf.len() {
        boxes += 1;
        if boxes > MAX_TRACK_CHILDREN {
            return Err(invalid("MP4", "too many boxes in minf"));
        }
        let Some((typ, payload, next)) = read_box(minf, pos)? else {
            break;
        };
        if &typ == b"stbl" {
            parse_stbl(payload, info)?;
        }
        pos = next;
    }
    Ok(())
}

/// `stbl` → `stsd` (first match wins; later `stsd` boxes do not occur).
fn parse_stbl(stbl: &[u8], info: &mut TrakInfo) -> Result<(), VideoProbeError> {
    let mut pos = 0usize;
    let mut boxes = 0usize;
    while pos + 8 <= stbl.len() {
        boxes += 1;
        if boxes > MAX_TRACK_CHILDREN {
            return Err(invalid("MP4", "too many boxes in stbl"));
        }
        let Some((typ, payload, next)) = read_box(stbl, pos)? else {
            break;
        };
        if &typ == b"stsd" && info.codec.is_none() {
            info.codec = parse_stsd(payload)?;
        }
        pos = next;
    }
    Ok(())
}

/// Read the box header at `pos` inside `data`.
///
/// Returns `(type, payload, offset-of-next-box)`, or `None` at a clean end
/// (fewer than 8 header bytes left). A size of 0 means "to end of enclosing
/// data"; a size of 1 means a 64-bit largesize follows. Any size that does
/// not fit inside `data` is a typed error, never a wrap or an allocation.
pub(crate) fn read_box(data: &[u8], pos: usize) -> Result<Option<([u8; 4], &[u8], usize)>, VideoProbeError> {
    if pos + 8 > data.len() {
        return Ok(None);
    }
    let size = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
    let typ = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];

    let (header_len, box_len) = match size {
        0 => (8usize, data.len() - pos),
        1 => {
            if pos + 16 > data.len() {
                return Err(truncated("MP4", "64-bit box size truncated"));
            }
            let largesize = u64::from_be_bytes([
                data[pos + 8],
                data[pos + 9],
                data[pos + 10],
                data[pos + 11],
                data[pos + 12],
                data[pos + 13],
                data[pos + 14],
                data[pos + 15],
            ]);
            let box_len = usize::try_from(largesize)
                .map_err(|_| invalid("MP4", "box size exceeds the address space"))?;
            (16usize, box_len)
        }
        n => (8usize, n as usize),
    };

    if box_len < header_len {
        return Err(invalid("MP4", "box size smaller than its own header"));
    }
    let end = pos
        .checked_add(box_len)
        .ok_or_else(|| invalid("MP4", "box size overflows the offset"))?;
    if end > data.len() {
        return Err(truncated("MP4", "box extends past the end of the data"));
    }
    Ok(Some((typ, &data[pos + header_len..end], end)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::VideoFormat;

    // ---- hand-built MP4 vectors -----------------------------------------

    /// Wrap `payload` in an ISO-BMFF box with the given type.
    fn bx(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(8 + payload.len());
        v.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        v.extend_from_slice(typ);
        v.extend_from_slice(payload);
        v
    }

    /// The 36-byte unity display matrix shared by mvhd/tkhd.
    fn unity_matrix() -> Vec<u8> {
        let mut m = Vec::with_capacity(36);
        for word in [
            0x0001_0000u32,
            0,
            0,
            0,
            0x0001_0000,
            0,
            0,
            0,
            0x4000_0000,
        ] {
            m.extend_from_slice(&word.to_be_bytes());
        }
        m
    }

    /// `mvhd` version 0 payload: timescale + 32-bit duration.
    fn mvhd_v0(timescale: u32, duration: u32) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&[0, 0, 0, 0]); // version 0 + flags
        p.extend_from_slice(&0u32.to_be_bytes()); // creation
        p.extend_from_slice(&0u32.to_be_bytes()); // modification
        p.extend_from_slice(&timescale.to_be_bytes());
        p.extend_from_slice(&duration.to_be_bytes());
        p.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
        p.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
        p.extend_from_slice(&[0u8; 10]); // reserved
        p.extend_from_slice(&unity_matrix());
        p.extend_from_slice(&[0u8; 24]); // pre_defined
        p.extend_from_slice(&2u32.to_be_bytes()); // next_track_ID
        p
    }

    /// `mvhd` version 1 payload: timescale + 64-bit duration.
    fn mvhd_v1(timescale: u32, duration: u64) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&[1, 0, 0, 0]); // version 1 + flags
        p.extend_from_slice(&0u64.to_be_bytes()); // creation
        p.extend_from_slice(&0u64.to_be_bytes()); // modification
        p.extend_from_slice(&timescale.to_be_bytes());
        p.extend_from_slice(&duration.to_be_bytes());
        p.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
        p.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
        p.extend_from_slice(&[0u8; 10]); // reserved
        p.extend_from_slice(&unity_matrix());
        p.extend_from_slice(&[0u8; 24]); // pre_defined
        p.extend_from_slice(&2u32.to_be_bytes()); // next_track_ID
        p
    }

    /// `tkhd` version 0 payload with 16.16 fixed-point width/height.
    fn tkhd_v0(width: u32, height: u32) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&[0, 0, 0, 0]); // version 0 + flags
        p.extend_from_slice(&0u32.to_be_bytes()); // creation
        p.extend_from_slice(&0u32.to_be_bytes()); // modification
        p.extend_from_slice(&1u32.to_be_bytes()); // track_ID
        p.extend_from_slice(&0u32.to_be_bytes()); // reserved
        p.extend_from_slice(&0u32.to_be_bytes()); // duration
        p.extend_from_slice(&[0u8; 8]); // reserved
        p.extend_from_slice(&0u16.to_be_bytes()); // layer
        p.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
        p.extend_from_slice(&0u16.to_be_bytes()); // volume
        p.extend_from_slice(&0u16.to_be_bytes()); // reserved
        p.extend_from_slice(&unity_matrix());
        p.extend_from_slice(&(width << 16).to_be_bytes());
        p.extend_from_slice(&(height << 16).to_be_bytes());
        p
    }

    /// `tkhd` version 1 payload with 16.16 fixed-point width/height.
    fn tkhd_v1(width: u32, height: u32) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&[1, 0, 0, 0]); // version 1 + flags
        p.extend_from_slice(&0u64.to_be_bytes()); // creation
        p.extend_from_slice(&0u64.to_be_bytes()); // modification
        p.extend_from_slice(&1u32.to_be_bytes()); // track_ID
        p.extend_from_slice(&0u32.to_be_bytes()); // reserved
        p.extend_from_slice(&0u64.to_be_bytes()); // duration
        p.extend_from_slice(&[0u8; 8]); // reserved
        p.extend_from_slice(&0u16.to_be_bytes()); // layer
        p.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
        p.extend_from_slice(&0u16.to_be_bytes()); // volume
        p.extend_from_slice(&0u16.to_be_bytes()); // reserved
        p.extend_from_slice(&unity_matrix());
        p.extend_from_slice(&(width << 16).to_be_bytes());
        p.extend_from_slice(&(height << 16).to_be_bytes());
        p
    }

    /// `hdlr` payload with the given 4-byte handler type.
    fn hdlr(handler: &[u8; 4]) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&[0, 0, 0, 0]); // version/flags
        p.extend_from_slice(&[0, 0, 0, 0]); // pre_defined
        p.extend_from_slice(handler);
        p.extend_from_slice(&[0u8; 12]); // reserved
        p.extend_from_slice(b"probe\0"); // name
        p
    }

    /// `stsd` payload holding one sample entry with the given fourcc.
    ///
    /// The entry is a full box of its own: an 8-byte header (size + fourcc)
    /// followed by 8 bytes of sample-entry body, so the entry size field
    /// counts 16 — exactly what a real muxer writes.
    fn stsd(fourcc: &[u8; 4]) -> Vec<u8> {
        let mut entry_body = Vec::new();
        entry_body.extend_from_slice(&[0u8; 6]); // reserved
        entry_body.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
        let entry = bx(fourcc, &entry_body);
        let mut p = Vec::new();
        p.extend_from_slice(&[0, 0, 0, 0]); // version/flags
        p.extend_from_slice(&1u32.to_be_bytes()); // entry_count
        p.extend_from_slice(&entry);
        p
    }

    /// Assemble a one-video-track `moov` box from its `tkhd` + `mvhd`
    /// payloads (handler `vide`, codec `avc1`).
    fn mp4_moov(tkhd_payload: &[u8], mvhd_payload: &[u8]) -> Vec<u8> {
        let mdia = {
            let mut m = bx(b"hdlr", &hdlr(b"vide"));
            m.extend_from_slice(&bx(b"minf", &bx(b"stbl", &bx(b"stsd", &stsd(b"avc1")))));
            m
        };
        let trak = {
            let mut t = bx(b"tkhd", tkhd_payload);
            t.extend_from_slice(&bx(b"mdia", &mdia));
            t
        };
        let mut moov_payload = bx(b"mvhd", mvhd_payload);
        moov_payload.extend_from_slice(&bx(b"trak", &trak));
        bx(b"moov", &moov_payload)
    }

    /// The reference vector: `ftyp` + 320×240, 5 s, avc1 `moov`.
    fn mp4_vector() -> Vec<u8> {
        let ftyp = {
            let mut f = Vec::new();
            f.extend_from_slice(b"isom");
            f.extend_from_slice(&0u32.to_be_bytes());
            f.extend_from_slice(b"isom");
            f
        };
        let mut out = bx(b"ftyp", &ftyp);
        out.extend_from_slice(&mp4_moov(&tkhd_v0(320, 240), &mvhd_v0(1000, 5000)));
        out
    }

    // ---- tests -----------------------------------------------------------

    #[test]
    fn minimal_mp4_probes_exact_metadata() {
        let meta = probe_mp4(&mp4_vector()).unwrap();
        assert_eq!(meta.width, 320);
        assert_eq!(meta.height, 240);
        assert_eq!(meta.duration, 5.0);
        assert_eq!(meta.codec, "avc1");
        assert_eq!(meta.format, VideoFormat::Mp4);
    }

    #[test]
    fn mvhd_version1_64bit_duration() {
        // 90000 timescale, 90_000_000 units = 1000 s.
        let data = mp4_moov(&tkhd_v0(1920, 1080), &mvhd_v1(90000, 90_000_000));
        let meta = probe_mp4(&data).unwrap();
        assert_eq!(meta.width, 1920);
        assert_eq!(meta.height, 1080);
        assert_eq!(meta.duration, 1000.0);
    }

    #[test]
    fn tkhd_version1_dimensions() {
        let data = mp4_moov(&tkhd_v1(640, 480), &mvhd_v0(600, 1200));
        let meta = probe_mp4(&data).unwrap();
        assert_eq!(meta.width, 640);
        assert_eq!(meta.height, 480);
        assert_eq!(meta.duration, 2.0);
    }

    #[test]
    fn unknown_duration_is_infinity() {
        let data = mp4_moov(&tkhd_v0(320, 240), &mvhd_v0(1000, u32::MAX));
        let meta = probe_mp4(&data).unwrap();
        assert!(meta.duration.is_infinite());
    }

    #[test]
    fn codec_fourcc_is_reported() {
        let mut data = mp4_vector();
        // Patch the stsd entry fourcc (search for the "avc1" we wrote).
        let at = data
            .windows(4)
            .position(|w| w == b"avc1")
            .expect("avc1 in vector");
        data[at..at + 4].copy_from_slice(b"hvc1");
        let meta = probe_mp4(&data).unwrap();
        assert_eq!(meta.codec, "hvc1");
    }

    #[test]
    fn moov_after_mdat_is_found() {
        let mut data = bx(b"ftyp", b"isom");
        // A 64-byte mdat ahead of moov, as produced by streaming muxers.
        data.extend_from_slice(&bx(b"mdat", &[0u8; 64]));
        data.extend_from_slice(&mp4_moov(&tkhd_v0(320, 240), &mvhd_v0(1000, 5000)));
        let meta = probe_mp4(&data).unwrap();
        assert_eq!((meta.width, meta.height), (320, 240));
    }

    #[test]
    fn audio_only_trak_is_unsupported() {
        let mdia = {
            let mut m = bx(b"hdlr", &hdlr(b"soun"));
            m.extend_from_slice(&bx(b"minf", &bx(b"stbl", &bx(b"stsd", &stsd(b"mp4a")))));
            m
        };
        let trak = {
            let mut t = bx(b"tkhd", &tkhd_v0(0, 0));
            t.extend_from_slice(&bx(b"mdia", &mdia));
            t
        };
        let mut moov_payload = bx(b"mvhd", &mvhd_v0(1000, 5000));
        moov_payload.extend_from_slice(&bx(b"trak", &trak));
        let moov = bx(b"moov", &moov_payload);
        let err = probe_mp4(&moov).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Unsupported { .. }),
            "expected Unsupported, got {err:?}"
        );
    }

    #[test]
    fn video_trak_is_selected_after_audio_trak() {
        let audio_mdia = {
            let mut m = bx(b"hdlr", &hdlr(b"soun"));
            m.extend_from_slice(&bx(b"minf", &bx(b"stbl", &bx(b"stsd", &stsd(b"mp4a")))));
            m
        };
        let audio_trak = {
            let mut t = bx(b"tkhd", &tkhd_v0(0, 0));
            t.extend_from_slice(&bx(b"mdia", &audio_mdia));
            t
        };
        let video_mdia = {
            let mut m = bx(b"hdlr", &hdlr(b"vide"));
            m.extend_from_slice(&bx(b"minf", &bx(b"stbl", &bx(b"stsd", &stsd(b"avc1")))));
            m
        };
        let video_trak = {
            let mut t = bx(b"tkhd", &tkhd_v0(1280, 720));
            t.extend_from_slice(&bx(b"mdia", &video_mdia));
            t
        };
        let mut moov_payload = bx(b"mvhd", &mvhd_v0(30000, 60000));
        moov_payload.extend_from_slice(&bx(b"trak", &audio_trak));
        moov_payload.extend_from_slice(&bx(b"trak", &video_trak));
        let moov = bx(b"moov", &moov_payload);
        let meta = probe_mp4(&moov).unwrap();
        assert_eq!((meta.width, meta.height), (1280, 720));
        assert_eq!(meta.codec, "avc1");
        assert_eq!(meta.duration, 2.0);
    }

    #[test]
    fn moov_without_trak_is_unsupported() {
        let moov = bx(b"moov", &bx(b"mvhd", &mvhd_v0(1000, 5000)));
        let err = probe_mp4(&moov).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Unsupported { .. }),
            "expected Unsupported, got {err:?}"
        );
    }

    #[test]
    fn no_moov_is_unsupported() {
        let data = bx(b"ftyp", b"isom");
        let err = probe_mp4(&data).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Unsupported { .. }),
            "expected Unsupported, got {err:?}"
        );
    }

    #[test]
    fn truncated_moov_is_truncated_error() {
        let full = mp4_vector();
        // Cut the file inside the moov box.
        let cut = &full[..full.len() - 12];
        let err = probe_mp4(cut).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Truncated { .. }),
            "expected Truncated, got {err:?}"
        );
    }

    #[test]
    fn box_size_past_end_is_truncated_error() {
        let mut data = mp4_vector();
        // Inflate the moov box size by 1000 bytes.
        let moov_at = data
            .windows(4)
            .position(|w| w == b"moov")
            .expect("moov in vector")
            - 4;
        let size = u32::from_be_bytes([
            data[moov_at],
            data[moov_at + 1],
            data[moov_at + 2],
            data[moov_at + 3],
        ]);
        data[moov_at..moov_at + 4].copy_from_slice(&(size + 1000).to_be_bytes());
        let err = probe_mp4(&data).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Truncated { .. }),
            "expected Truncated, got {err:?}"
        );
    }

    #[test]
    fn box_size_smaller_than_header_is_invalid() {
        let mut data = mp4_vector();
        // Corrupt the ftyp box size to 4 (< the 8-byte header).
        data[0..4].copy_from_slice(&4u32.to_be_bytes());
        let err = probe_mp4(&data).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Invalid { .. }),
            "expected Invalid, got {err:?}"
        );
    }

    #[test]
    fn zero_timescale_is_invalid() {
        let data = mp4_moov(&tkhd_v0(320, 240), &mvhd_v0(0, 5000));
        let err = probe_mp4(&data).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Invalid { .. }),
            "expected Invalid, got {err:?}"
        );
    }

    #[test]
    fn short_mvhd_is_truncated() {
        // mvhd payload of 8 bytes: version/flags + a few bytes only.
        let moov = bx(b"moov", &bx(b"mvhd", &[0, 0, 0, 0, 0, 0, 0, 0]));
        let err = probe_mp4(&moov).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Truncated { .. }),
            "expected Truncated, got {err:?}"
        );
    }

    #[test]
    fn unknown_mvhd_version_is_invalid() {
        let mut p = mvhd_v0(1000, 5000);
        p[0] = 9;
        let data = mp4_moov(&tkhd_v0(320, 240), &p);
        let err = probe_mp4(&data).unwrap_err();
        assert!(
            matches!(err, VideoProbeError::Invalid { .. }),
            "expected Invalid, got {err:?}"
        );
    }

    #[test]
    fn zero_sized_moov_extends_to_end_of_data() {
        // A moov with size 0 runs to EOF; trailing bytes must not break it.
        let mut data = mp4_vector();
        let moov_at = data
            .windows(4)
            .position(|w| w == b"moov")
            .expect("moov in vector")
            - 4;
        data[moov_at..moov_at + 4].copy_from_slice(&0u32.to_be_bytes());
        let meta = probe_mp4(&data).unwrap();
        assert_eq!((meta.width, meta.height), (320, 240));
    }
}
