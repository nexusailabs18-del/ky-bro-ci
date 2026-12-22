//! fMP4 / ISO-BMFF segment parser + media range-request model — KYVELIX-W248A.
//!
//! W234A left MP4/fMP4 segments for media destinations ORB-blocked because
//! kyvelix does not model media range requests: the media element's
//! follow-up `Range` fetches never existed, so a `video/mp4` body could not
//! be told apart from a document smuggling MP4 magic. This module lands the
//! **media-owned half** of that gap — the same staged shape as
//! [`super::hls`] (parser first, no engine wiring yet):
//!
//! 1. **A minimal ISOBMFF box parser** — `ftyp`/`styp`, `moov`
//!    (`mvhd`/`trak`/`tkhd`/`mdia`/`hdlr`/`minf`/`stbl`/`stsd`), `mdat`,
//!    `moof` (`mfhd`/`traf`/`tfhd`/`tfdt`). Enough to tell an
//!    initialization segment from a media fragment and to say which byte
//!    ranges of the body carry which box.
//! 2. **Segment classification** — [`MediaSegmentKind`] buckets a segment
//!    as fMP4 init / fMP4 media / MPEG-TS / WebM / audio / other media /
//!    non-media / unknown. This is the signal a media-destination ORB
//!    carve-out needs; it is a heuristic, not a security boundary.
//! 3. **A range-request helper** — [`ByteRange`] / [`ByteRangeSpec`] /
//!    [`ContentRange`] model the `Range` request and `Content-Range`
//!    response sides of a media fetch, and [`Fmp4Segment::segment_ranges`]
//!    turns a parsed segment into the byte ranges a media pipeline
//!    actually needs (init segment, one range per fragment).
//!
//! ## What it deliberately does not do
//!
//! No sample tables (`stts`/`stss`/`stsc`/`stsz`/`stco`), no `trun` sample
//! runs, no decryption, no decode — this is a demuxer's *header* layer, the
//! fMP4 counterpart of [`super::mp4::probe_mp4`]. Every box size is
//! validated against the bytes present before use and every scan level
//! carries its own element budget, so a corrupt or hostile file fails with
//! a typed error instead of looping or allocating. No new dependency: pure
//! `std`, same in-tree policy as the GIF/BMP/WAV parsers.
//!
//! ## Layout
//!
//! ```text
//!  ftyp / styp            → major + compatible brands
//!  moov                   → initialization segment
//!   ├─ mvhd               → timescale + duration
//!   └─ trak               → tkhd (id, 16.16 w/h) · mdia/hdlr (handler)
//!                             · minf/stbl/stsd (sample-entry fourcc)
//!  moof                   → movie fragment (media segment)
//!   ├─ mfhd               → fragment sequence number
//!   └─ traf               → tfhd (track id) · tfdt (base decode time)
//!  mdat                   → the fragment's media data
//! ```

use thiserror::Error;

/// Largest fMP4 payload we will parse, in bytes. A media segment is a few
/// MiB at most; 64 MiB is far beyond any legitimate fragment and keeps a
/// hostile "segment" off the allocation path.
pub const MAX_FMP4_BYTES: usize = 64 << 20;
/// Budget: top-level boxes scanned in one segment.
const MAX_FMP4_BOXES: usize = 4096;
/// Budget: children scanned inside `moov`.
const MAX_MOOV_CHILDREN: usize = 512;
/// Budget: children scanned inside `moof` / `trak` / `mdia` / `minf` / `stbl`.
const MAX_TRACK_CHILDREN: usize = 256;
/// Budget: tracks recorded from `moov/trak`.
const MAX_FMP4_TRACKS: usize = 64;
/// Budget: movie fragments recorded from `moof`.
const MAX_FMP4_FRAGMENTS: usize = 4096;
/// Budget: compatible brands recorded from `ftyp`/`styp`.
const MAX_FMP4_BRANDS: usize = 32;

/// Why an fMP4 segment could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Fmp4Error {
    #[error("fMP4 data too large: {detail}")]
    TooLarge { detail: String },
    #[error("truncated fMP4 data: {detail}")]
    Truncated { detail: String },
    #[error("invalid fMP4 data: {detail}")]
    Invalid { detail: String },
    #[error("not an ISO-BMFF segment: {detail}")]
    NotFmp4 { detail: String },
}

fn too_large(detail: impl Into<String>) -> Fmp4Error {
    Fmp4Error::TooLarge {
        detail: detail.into(),
    }
}

fn truncated(detail: impl Into<String>) -> Fmp4Error {
    Fmp4Error::Truncated {
        detail: detail.into(),
    }
}

fn invalid(detail: impl Into<String>) -> Fmp4Error {
    Fmp4Error::Invalid {
        detail: detail.into(),
    }
}

fn not_fmp4(detail: impl Into<String>) -> Fmp4Error {
    Fmp4Error::NotFmp4 {
        detail: detail.into(),
    }
}

// ---------------------------------------------------------------------------
// Byte ranges (RFC 9110 §14.1.2) — the range-request helper
// ---------------------------------------------------------------------------

/// One inclusive byte range `start..=end` of a response body.
///
/// The unit the media element's follow-up fetches use: `Range: bytes=0-1`
/// for the first two bytes of an init segment, `Range: bytes=720-` for the
/// rest of it. Offsets are absolute within the body, never relative to a
/// box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ByteRange {
    /// First byte of the range (inclusive).
    pub start: u64,
    /// Last byte of the range (inclusive).
    pub end: u64,
}

impl ByteRange {
    /// A range covering exactly `[start, end_inclusive]`. `None` when the
    /// bounds are inverted (an unsatisfiable or malformed range).
    pub fn new(start: u64, end_inclusive: u64) -> Option<Self> {
        if end_inclusive < start {
            return None;
        }
        Some(Self {
            start,
            end: end_inclusive,
        })
    }

    /// Number of bytes covered.
    pub fn len(&self) -> u64 {
        self.end - self.start + 1
    }

    /// Whether the range covers no bytes (never true for a constructed
    /// range; kept for symmetry with `len`).
    pub fn is_empty(&self) -> bool {
        self.end < self.start
    }

    /// One past the last covered byte — the offset the next range starts at.
    pub fn end_exclusive(&self) -> u64 {
        self.end + 1
    }

    /// Whether `offset` falls inside the range.
    pub fn contains(&self, offset: u64) -> bool {
        offset >= self.start && offset <= self.end
    }

    /// Whether the two ranges share at least one byte.
    pub fn overlaps(&self, other: &Self) -> bool {
        self.start <= other.end && other.start <= self.end
    }

    /// The shared part of two ranges, when they overlap.
    pub fn intersection(&self, other: &Self) -> Option<Self> {
        if !self.overlaps(other) {
            return None;
        }
        Some(Self {
            start: self.start.max(other.start),
            end: self.end.min(other.end),
        })
    }

    /// Clamp the range to a body of `total` bytes. `None` means
    /// *unsatisfiable* — the range starts past the end of the body, which
    /// is the 416 `Range Not Satisfiable` case (RFC 9110 §15.5.17).
    pub fn clamped_to(&self, total: u64) -> Option<Self> {
        if self.start >= total {
            return None;
        }
        Some(Self {
            start: self.start,
            end: self.end.min(total.saturating_sub(1)),
        })
    }

    /// Serialize as a `Range` header value (`bytes=0-1023`).
    pub fn to_header(&self) -> String {
        format!("bytes={}-{}", self.start, self.end)
    }
}

/// A parsed `Range` header value, `bytes` unit only (RFC 9110 §14.1.2).
///
/// The open-ended forms cannot be resolved without knowing the body
/// length, so parsing stops here and [`ByteRangeSpec::resolve`] finishes
/// the job once the total length is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteRangeSpec {
    /// `bytes=first-last`, or `bytes=first-` when `last` is `None`.
    From { first: u64, last: Option<u64> },
    /// `bytes=-n` — the final `n` bytes of the body.
    Suffix { length: u64 },
}

impl ByteRangeSpec {
    /// Parse a `Range` header value. Returns `None` for a non-`bytes`
    /// unit, an inverted range, or anything unparseable.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        let rest = value.strip_prefix("bytes=")?.trim();
        if rest.is_empty() {
            return None;
        }
        if let Some(suffix) = rest.strip_prefix('-') {
            let length: u64 = suffix.parse().ok()?;
            if length == 0 {
                return None;
            }
            return Some(Self::Suffix { length });
        }
        let (first, last) = match rest.split_once('-') {
            Some((first, last)) => {
                let first: u64 = first.parse().ok()?;
                let last = if last.is_empty() {
                    None
                } else {
                    Some(last.parse::<u64>().ok()?)
                };
                (first, last)
            }
            None => return None,
        };
        if let Some(last) = last {
            if last < first {
                return None;
            }
        }
        Some(Self::From { first, last })
    }

    /// Resolve against a body of `total` bytes. `None` means
    /// unsatisfiable (416).
    pub fn resolve(&self, total: u64) -> Option<ByteRange> {
        match *self {
            Self::From { first, last } => {
                let end = last.unwrap_or(total.saturating_sub(1));
                ByteRange::new(first, end)?.clamped_to(total)
            }
            Self::Suffix { length } => {
                if total == 0 || length == 0 {
                    return None;
                }
                let start = total.saturating_sub(length);
                ByteRange::new(start, total - 1)
            }
        }
    }

    /// Parse and resolve in one step. `None` means the header was
    /// unparseable **or** unsatisfiable against `total`.
    pub fn parse_and_resolve(value: &str, total: u64) -> Option<ByteRange> {
        Self::parse(value)?.resolve(total)
    }
}

/// A parsed `Content-Range` header value (`bytes 0-1023/4096`).
///
/// The response side of a media range request. `bytes */4096` (the 416
/// form) carries no range and parses as `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRange {
    /// The range this response carries.
    pub range: ByteRange,
    /// Total length of the complete body.
    pub complete_length: u64,
}

impl ContentRange {
    /// Parse `bytes first-last/complete`. `None` for the unsatisfied
    /// form (`bytes */n`), a non-`bytes` unit, or garbage.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        let rest = value.strip_prefix("bytes ")?;
        let (range_part, complete) = rest.split_once('/')?;
        let complete: u64 = if complete == "*" {
            return None;
        } else {
            complete.parse().ok()?
        };
        let (first, last) = range_part.split_once('-')?;
        let first: u64 = first.parse().ok()?;
        let last: u64 = last.parse().ok()?;
        let range = ByteRange::new(first, last)?;
        if range.end >= complete {
            return None;
        }
        Some(Self {
            range,
            complete_length: complete,
        })
    }

    /// Serialize as a `Content-Range` header value.
    pub fn to_header(&self) -> String {
        format!(
            "bytes {}-{}/{}",
            self.range.start, self.range.end, self.complete_length
        )
    }

    /// Whether the range covers the whole body (a 200-shaped answer).
    pub fn is_complete(&self) -> bool {
        self.range.start == 0 && self.range.end + 1 == self.complete_length
    }
}

// ---------------------------------------------------------------------------
// Box layer
// ---------------------------------------------------------------------------

/// One ISOBMFF box header, with offsets absolute to the parsed buffer.
///
/// A box is a 32-bit size, a fourcc type, then the payload; a size of `1`
/// means the real size is a 64-bit `largesize` in the next 8 bytes, and a
/// size of `0` means "to the end of the enclosing scope".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fmp4Box {
    /// Offset of the size field (the first byte of the box).
    pub offset: u64,
    /// Total box size, header included.
    pub size: u64,
    /// Box type fourcc.
    pub typ: [u8; 4],
    /// Offset of the payload (just past the 8- or 16-byte header).
    pub payload_offset: u64,
    /// Payload length in bytes.
    pub payload_len: u64,
}

impl Fmp4Box {
    /// One past the last byte of the box.
    pub fn end(&self) -> u64 {
        self.offset + self.size
    }

    /// The box type fourcc.
    pub fn fourcc(&self) -> &[u8; 4] {
        &self.typ
    }

    /// The box type as a lossy ASCII string (`"moov"`, `"tkhd"`, …).
    pub fn type_str(&self) -> String {
        fourcc_string(&self.typ)
    }

    /// Whether the box type equals `fourcc`.
    pub fn is(&self, fourcc: &[u8; 4]) -> bool {
        &self.typ == fourcc
    }

    /// The box payload as a slice of `data`. Empty when the box lies
    /// outside `data` (only possible for a hand-built header).
    pub fn payload<'a>(&self, data: &'a [u8]) -> &'a [u8] {
        slice_of(data, self.payload_offset, self.payload_len)
    }
}

/// Fourcc → lossy ASCII (unknown bytes become `?`).
pub fn fourcc_string(fourcc: &[u8; 4]) -> String {
    let mut s = String::with_capacity(4);
    for &b in fourcc {
        s.push(if b.is_ascii_graphic() { b as char } else { '?' });
    }
    s
}

/// Read the box header at `pos`, bounded by `limit` (an absolute offset
/// into `data`). `Ok(None)` means "fewer than 8 bytes left" — the normal
/// end of a scan.
fn read_box_at(data: &[u8], pos: usize, limit: usize) -> Result<Option<Fmp4Box>, Fmp4Error> {
    let limit = limit.min(data.len());
    if pos + 8 > limit {
        return Ok(None);
    }
    let size32 = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
    let typ = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];

    let (header_len, box_len) = match size32 {
        0 => (8usize, limit - pos),
        1 => {
            if pos + 16 > limit {
                return Err(truncated("64-bit box size truncated"));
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
                .map_err(|_| invalid("box size exceeds the address space"))?;
            (16usize, box_len)
        }
        n => (8usize, n as usize),
    };

    if box_len < header_len {
        return Err(invalid("box size smaller than its own header"));
    }
    let end = pos
        .checked_add(box_len)
        .ok_or_else(|| invalid("box size overflows the offset"))?;
    if end > limit {
        return Err(truncated("box extends past the end of its scope"));
    }
    Ok(Some(Fmp4Box {
        offset: pos as u64,
        size: box_len as u64,
        typ,
        payload_offset: (pos + header_len) as u64,
        payload_len: (box_len - header_len) as u64,
    }))
}

/// Scan the top-level boxes of an ISO-BMFF buffer, in file order.
///
/// Bounded by [`MAX_FMP4_BOXES`]; a buffer with more top-level boxes than
/// that is rejected rather than scanned. Use [`parse_fmp4`] when the
/// segment's structure (tracks, fragments, ranges) is wanted.
pub fn scan_fmp4_boxes(data: &[u8]) -> Result<Vec<Fmp4Box>, Fmp4Error> {
    if data.len() > MAX_FMP4_BYTES {
        return Err(too_large(format!(
            "{} bytes exceeds the {MAX_FMP4_BYTES}-byte fMP4 limit",
            data.len()
        )));
    }
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(b) = read_box_at(data, pos, data.len())? {
        out.push(b);
        if out.len() > MAX_FMP4_BOXES {
            return Err(invalid("too many top-level boxes"));
        }
        pos = b.end() as usize;
    }
    Ok(out)
}

/// Whether `fourcc` is a box type that starts a plausible ISO-BMFF
/// stream. Mirrors the sniff set [`super::classify_segment_bytes`] uses.
fn is_isobmff_box_type(fourcc: &[u8; 4]) -> bool {
    matches!(
        fourcc,
        b"ftyp" | b"styp" | b"moov" | b"moof" | b"mdat" | b"sidx" | b"emsg" | b"pdin"
    )
}

// ---------------------------------------------------------------------------
// Small fixed-width readers
// ---------------------------------------------------------------------------

/// Bounds-checked slice of `data` starting at `offset`.
fn slice_of(data: &[u8], offset: u64, len: u64) -> &[u8] {
    let offset = offset as usize;
    let len = len as usize;
    if offset > data.len() || len > data.len() - offset {
        return &[];
    }
    &data[offset..offset + len]
}

/// Take `n` bytes from the front of `b`, or a typed truncation error.
fn take(b: &[u8], n: usize) -> Result<&[u8], Fmp4Error> {
    if b.len() < n {
        return Err(truncated(format!("expected {n} bytes, found {}", b.len())));
    }
    Ok(&b[..n])
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn be64(b: &[u8]) -> u64 {
    u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

/// Split a full box into `(version, body-after-version-and-flags)`.
fn full_box(payload: &[u8]) -> Result<(u8, &[u8]), Fmp4Error> {
    let head = take(payload, 4)?;
    Ok((head[0], &payload[4..]))
}

/// 16.16 fixed-point → integer pixels.
fn fixed_16_16(v: u32) -> u32 {
    v >> 16
}
// ---------------------------------------------------------------------------
// Segment layer
// ---------------------------------------------------------------------------

/// One `moov/trak`, reduced to the fields a media destination needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fmp4Track {
    /// `tkhd` track id.
    pub track_id: u32,
    /// `mdia/hdlr` handler type (`vide`, `soun`, …). Zeroed when absent.
    pub handler: [u8; 4],
    /// `tkhd` 16.16 fixed-point display width. `0` when the box is too
    /// short to carry it.
    pub width: u32,
    /// `tkhd` 16.16 fixed-point display height.
    pub height: u32,
    /// `stsd` first sample-entry fourcc (`avc1`, `mp4a`, `av01`, …).
    pub codec: Option<[u8; 4]>,
}

/// One `moof` movie fragment, plus the `mdat` that follows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fmp4Fragment {
    /// The `moof` box.
    pub moof: Fmp4Box,
    /// `mfhd` sequence number, when present.
    pub sequence: Option<u32>,
    /// First `traf/tfhd` track id, when present.
    pub track_id: Option<u32>,
    /// First `traf/tfdt` base media decode time, in media timescale units.
    pub base_media_decode_time: Option<u64>,
    /// The `mdat` that follows this `moof` in the buffer, when present.
    pub mdat: Option<Fmp4Box>,
}

impl Fmp4Fragment {
    /// The byte range covering `moof` … end of its `mdat` — the range a
    /// media element fetches to append one fragment.
    pub fn range(&self) -> ByteRange {
        let end = self
            .mdat
            .map(|m| m.end())
            .unwrap_or_else(|| self.moof.end());
        ByteRange {
            start: self.moof.offset,
            end: end.saturating_sub(1),
        }
    }
}

/// A parsed fMP4 segment: initialization segment, media fragment, or both.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Fmp4Segment {
    /// Byte length of the parsed buffer.
    pub len: u64,
    /// `ftyp`/`styp` box, when present.
    pub ftyp: Option<Fmp4Box>,
    /// `ftyp`/`styp` major brand.
    pub major_brand: Option<[u8; 4]>,
    /// `ftyp`/`styp` compatible brands, bounded by [`MAX_FMP4_BRANDS`].
    pub compatible_brands: Vec<[u8; 4]>,
    /// `moov` box — present in an initialization segment.
    pub moov: Option<Fmp4Box>,
    /// `mvhd` movie timescale.
    pub timescale: Option<u32>,
    /// `mvhd` duration, in timescale units.
    pub duration_units: Option<u64>,
    /// Tracks declared by `moov/trak`, in file order.
    pub tracks: Vec<Fmp4Track>,
    /// Movie fragments (`moof` boxes), in file order.
    pub fragments: Vec<Fmp4Fragment>,
    /// `mdat` boxes, in file order.
    pub mdat: Vec<Fmp4Box>,
    /// Count of boxes that are neither parsed nor needed (`free`, `skip`,
    /// `sidx`, `emsg`, …).
    pub other_boxes: usize,
}

impl Fmp4Segment {
    /// An initialization segment: `moov` present, no `moof`.
    pub fn is_init(&self) -> bool {
        self.moov.is_some() && self.fragments.is_empty()
    }

    /// A media segment: at least one `moof` fragment.
    pub fn is_media(&self) -> bool {
        !self.fragments.is_empty()
    }

    /// The first `vide` track, when the segment declares one.
    pub fn video_track(&self) -> Option<&Fmp4Track> {
        self.tracks.iter().find(|t| &t.handler == b"vide")
    }

    /// The first `soun` track, when the segment declares one.
    pub fn audio_track(&self) -> Option<&Fmp4Track> {
        self.tracks.iter().find(|t| &t.handler == b"soun")
    }

    /// The video track's sample-entry fourcc as a string (`"avc1"`, …).
    pub fn codec(&self) -> Option<String> {
        self.video_track()
            .and_then(|t| t.codec)
            .map(|c| fourcc_string(&c))
    }

    /// `mvhd` duration in seconds, when both fields are present.
    pub fn duration_secs(&self) -> Option<f64> {
        match (self.timescale, self.duration_units) {
            (Some(ts), Some(units)) if ts > 0 => Some(units as f64 / ts as f64),
            _ => None,
        }
    }

    /// The byte range covering `ftyp` … end of `moov` — the range a media
    /// element fetches for the initialization segment. `None` when the
    /// segment carries no `moov`.
    pub fn init_range(&self) -> Option<ByteRange> {
        let start = self
            .ftyp
            .map(|b| b.offset)
            .or_else(|| self.moov.map(|b| b.offset))?;
        let end = self.moov.map(|b| b.end())?;
        Some(ByteRange {
            start,
            end: end.saturating_sub(1),
        })
    }

    /// One byte range per movie fragment (`moof` … end of its `mdat`).
    pub fn fragment_ranges(&self) -> Vec<ByteRange> {
        self.fragments.iter().map(Fmp4Fragment::range).collect()
    }

    /// Every byte range a media pipeline needs from this segment, in file
    /// order: the init segment first, then one range per fragment.
    pub fn segment_ranges(&self) -> SegmentRanges {
        SegmentRanges {
            init: self.init_range(),
            fragments: self.fragment_ranges(),
        }
    }
}

/// The byte ranges of an fMP4 segment that carry media data (W248A).
///
/// Disjoint and ordered, so `covered_bytes` is a plain sum. Everything
/// outside these ranges (`free`, `sidx`, `emsg`, padding) is not needed
/// to append the segment to a media buffer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SegmentRanges {
    /// `ftyp` … `moov` (the initialization segment), when present.
    pub init: Option<ByteRange>,
    /// One range per movie fragment, in file order.
    pub fragments: Vec<ByteRange>,
}

impl SegmentRanges {
    /// Whether the segment carries no media-bearing range at all.
    pub fn is_empty(&self) -> bool {
        self.init.is_none() && self.fragments.is_empty()
    }

    /// All ranges in file order.
    pub fn iter(&self) -> impl Iterator<Item = ByteRange> + '_ {
        self.init.into_iter().chain(self.fragments.iter().copied())
    }

    /// Total bytes covered by the ranges.
    pub fn covered_bytes(&self) -> u64 {
        self.iter().map(|r| r.len()).sum()
    }

    /// Whether any range shares a byte with `range`.
    pub fn overlaps(&self, range: ByteRange) -> bool {
        self.iter().any(|r| r.overlaps(&range))
    }

    /// Whether `range` lies entirely inside one of the ranges.
    pub fn covers(&self, range: ByteRange) -> bool {
        self.iter()
            .any(|r| r.start <= range.start && range.end <= r.end)
    }
}

/// Parse an fMP4 / ISO-BMFF segment (W248A).
///
/// Reads the box tree far enough to classify the segment and to compute
/// its media byte ranges. Non-ISO-BMFF input fails with
/// [`Fmp4Error::NotFmp4`]; a truncated or self-inconsistent box tree fails
/// with [`Fmp4Error::Truncated`] / [`Fmp4Error::Invalid`].
pub fn parse_fmp4(data: &[u8]) -> Result<Fmp4Segment, Fmp4Error> {
    if data.len() > MAX_FMP4_BYTES {
        return Err(too_large(format!(
            "{} bytes exceeds the {MAX_FMP4_BYTES}-byte fMP4 limit",
            data.len()
        )));
    }
    let mut seg = Fmp4Segment {
        len: data.len() as u64,
        ..Default::default()
    };
    // Peek the first box type before trusting its size: a non-ISOBMFF
    // body (HTML, JSON, random bytes) fails here as `NotFmp4`, not as a
    // bogus "truncated box".
    if data.len() >= 8 {
        let typ: [u8; 4] = data[4..8].try_into().expect("4 bytes");
        if !is_isobmff_box_type(&typ) && !typ.iter().all(u8::is_ascii_graphic) {
            return Err(not_fmp4(format!(
                "first box type `{}` is not an ISO-BMFF box type",
                fourcc_string(&typ)
            )));
        }
    }
    let mut pos = 0usize;
    let mut boxes = 0usize;
    while let Some(b) = read_box_at(data, pos, data.len())? {
        boxes += 1;
        if boxes > MAX_FMP4_BOXES {
            return Err(invalid("too many top-level boxes"));
        }
        match &b.typ {
            b"ftyp" | b"styp" => {
                if seg.ftyp.is_none() {
                    let (major, brands) = parse_brand_box(b.payload(data))?;
                    seg.ftyp = Some(b);
                    seg.major_brand = Some(major);
                    seg.compatible_brands = brands;
                }
            }
            b"moov" => {
                if seg.moov.is_none() {
                    seg.moov = Some(b);
                    parse_moov(data, &b, &mut seg)?;
                }
            }
            b"moof" => {
                if seg.fragments.len() >= MAX_FMP4_FRAGMENTS {
                    return Err(invalid("too many movie fragments"));
                }
                let frag = parse_moof(data, &b)?;
                seg.fragments.push(frag);
            }
            b"mdat" => {
                seg.mdat.push(b);
                // The `mdat` that follows a `moof` belongs to that fragment.
                if let Some(frag) = seg.fragments.iter_mut().rev().find(|f| f.mdat.is_none()) {
                    frag.mdat = Some(b);
                }
            }
            _ => seg.other_boxes += 1,
        }
        pos = b.end() as usize;
    }
    Ok(seg)
}

/// `ftyp`/`styp`: major brand, minor version, compatible brands.
fn parse_brand_box(payload: &[u8]) -> Result<([u8; 4], Vec<[u8; 4]>), Fmp4Error> {
    let head = take(payload, 8)?;
    let major = [head[0], head[1], head[2], head[3]];
    let mut brands = Vec::new();
    let mut off = 8usize;
    while off + 4 <= payload.len() {
        if brands.len() >= MAX_FMP4_BRANDS {
            break; // bounded, not an error: forward compatibility
        }
        brands.push([
            payload[off],
            payload[off + 1],
            payload[off + 2],
            payload[off + 3],
        ]);
        off += 4;
    }
    Ok((major, brands))
}

/// Walk `moov` for `mvhd` and every `trak`.
fn parse_moov(data: &[u8], moov: &Fmp4Box, seg: &mut Fmp4Segment) -> Result<(), Fmp4Error> {
    let mut pos = moov.payload_offset as usize;
    let limit = moov.end() as usize;
    let mut boxes = 0usize;
    while let Some(b) = read_box_at(data, pos, limit)? {
        boxes += 1;
        if boxes > MAX_MOOV_CHILDREN {
            return Err(invalid("too many boxes in moov"));
        }
        match &b.typ {
            b"mvhd" => {
                let (timescale, duration) = parse_mvhd(b.payload(data))?;
                seg.timescale = Some(timescale);
                seg.duration_units = Some(duration);
            }
            // Bounded, not an error: a segment with more tracks than the
            // budget keeps the ones already read.
            b"trak" if seg.tracks.len() < MAX_FMP4_TRACKS => {
                if let Some(track) = parse_trak(data, &b)? {
                    seg.tracks.push(track);
                }
            }
            _ => {}
        }
        pos = b.end() as usize;
    }
    Ok(())
}

/// `mvhd`: movie timescale + duration (version 0 and 1 layouts).
fn parse_mvhd(payload: &[u8]) -> Result<(u32, u64), Fmp4Error> {
    let (version, b) = full_box(payload)?;
    match version {
        0 => {
            // creation(4) modification(4) timescale(4) duration(4)
            let b = take(b, 16)?;
            Ok((be32(&b[8..12]), be32(&b[12..16]) as u64))
        }
        1 => {
            // creation(8) modification(8) timescale(4) duration(8)
            let b = take(b, 28)?;
            Ok((be32(&b[16..20]), be64(&b[20..28])))
        }
        v => Err(invalid(format!("unsupported mvhd version {v}"))),
    }
}

/// Walk one `trak` for `tkhd`, `mdia/hdlr` and `minf/stbl/stsd`.
fn parse_trak(data: &[u8], trak: &Fmp4Box) -> Result<Option<Fmp4Track>, Fmp4Error> {
    let mut track = Fmp4Track {
        track_id: 0,
        handler: [0, 0, 0, 0],
        width: 0,
        height: 0,
        codec: None,
    };
    let mut found = false;
    let mut pos = trak.payload_offset as usize;
    let limit = trak.end() as usize;
    let mut boxes = 0usize;
    while let Some(b) = read_box_at(data, pos, limit)? {
        boxes += 1;
        if boxes > MAX_TRACK_CHILDREN {
            return Err(invalid("too many boxes in trak"));
        }
        match &b.typ {
            b"tkhd" => {
                let (id, w, h) = parse_tkhd(b.payload(data))?;
                track.track_id = id;
                track.width = w;
                track.height = h;
                found = true;
            }
            b"mdia" => {
                parse_mdia(data, &b, &mut track)?;
                // A `trak` with a handler but no `tkhd` (some audio-only
                // init segments) is still a track.
                found = true;
            }
            _ => {}
        }
        pos = b.end() as usize;
    }
    Ok(if found { Some(track) } else { None })
}

/// `tkhd`: track id + 16.16 display width/height. A box too short to
/// carry the geometry leaves it at `0` rather than failing the segment.
fn parse_tkhd(payload: &[u8]) -> Result<(u32, u32, u32), Fmp4Error> {
    let (version, b) = full_box(payload)?;
    // Offsets inside the body (after version+flags):
    //  v0: track_ID at 8,  width/height at 72
    //  v1: track_ID at 16, width/height at 84
    let (id_off, geo_off) = match version {
        0 => (8usize, 72usize),
        1 => (16usize, 84usize),
        v => return Err(invalid(format!("unsupported tkhd version {v}"))),
    };
    let track_id = if b.len() >= id_off + 4 {
        be32(&b[id_off..id_off + 4])
    } else {
        0
    };
    let (width, height) = if b.len() >= geo_off + 8 {
        (
            fixed_16_16(be32(&b[geo_off..geo_off + 4])),
            fixed_16_16(be32(&b[geo_off + 4..geo_off + 8])),
        )
    } else {
        (0, 0)
    };
    Ok((track_id, width, height))
}

/// `mdia`: `hdlr` handler type + `minf/stbl/stsd` codec fourcc.
fn parse_mdia(data: &[u8], mdia: &Fmp4Box, track: &mut Fmp4Track) -> Result<(), Fmp4Error> {
    let mut pos = mdia.payload_offset as usize;
    let limit = mdia.end() as usize;
    let mut boxes = 0usize;
    while let Some(b) = read_box_at(data, pos, limit)? {
        boxes += 1;
        if boxes > MAX_TRACK_CHILDREN {
            return Err(invalid("too many boxes in mdia"));
        }
        match &b.typ {
            b"hdlr" => {
                let p = b.payload(data);
                if p.len() >= 12 {
                    track.handler = [p[8], p[9], p[10], p[11]];
                }
            }
            b"minf" => parse_minf(data, &b, track)?,
            _ => {}
        }
        pos = b.end() as usize;
    }
    Ok(())
}

/// `minf/stbl/stsd` — the first sample entry's fourcc is the codec.
fn parse_minf(data: &[u8], minf: &Fmp4Box, track: &mut Fmp4Track) -> Result<(), Fmp4Error> {
    let mut pos = minf.payload_offset as usize;
    let limit = minf.end() as usize;
    let mut boxes = 0usize;
    while let Some(b) = read_box_at(data, pos, limit)? {
        boxes += 1;
        if boxes > MAX_TRACK_CHILDREN {
            return Err(invalid("too many boxes in minf"));
        }
        if &b.typ == b"stbl" {
            parse_stbl(data, &b, track)?;
        }
        pos = b.end() as usize;
    }
    Ok(())
}

fn parse_stbl(data: &[u8], stbl: &Fmp4Box, track: &mut Fmp4Track) -> Result<(), Fmp4Error> {
    let mut pos = stbl.payload_offset as usize;
    let limit = stbl.end() as usize;
    let mut boxes = 0usize;
    while let Some(b) = read_box_at(data, pos, limit)? {
        boxes += 1;
        if boxes > MAX_TRACK_CHILDREN {
            return Err(invalid("too many boxes in stbl"));
        }
        if &b.typ == b"stsd" {
            let p = b.payload(data);
            if let Ok((_, body)) = full_box(p) {
                if body.len() >= 12 {
                    // entry_count(4) + first entry: size(4) + fourcc(4)
                    track.codec = Some([body[8], body[9], body[10], body[11]]);
                }
            }
        }
        pos = b.end() as usize;
    }
    Ok(())
}

/// Walk one `moof` for `mfhd` and its `traf` children.
fn parse_moof(data: &[u8], moof: &Fmp4Box) -> Result<Fmp4Fragment, Fmp4Error> {
    let mut frag = Fmp4Fragment {
        moof: *moof,
        sequence: None,
        track_id: None,
        base_media_decode_time: None,
        mdat: None,
    };
    let mut pos = moof.payload_offset as usize;
    let limit = moof.end() as usize;
    let mut boxes = 0usize;
    while let Some(b) = read_box_at(data, pos, limit)? {
        boxes += 1;
        if boxes > MAX_TRACK_CHILDREN {
            return Err(invalid("too many boxes in moof"));
        }
        match &b.typ {
            b"mfhd" => {
                let p = b.payload(data);
                if p.len() >= 8 {
                    frag.sequence = Some(be32(&p[4..8]));
                }
            }
            b"traf" => parse_traf(data, &b, &mut frag)?,
            _ => {}
        }
        pos = b.end() as usize;
    }
    Ok(frag)
}

/// `traf`: `tfhd` track id + `tfdt` base media decode time (first of each).
fn parse_traf(data: &[u8], traf: &Fmp4Box, frag: &mut Fmp4Fragment) -> Result<(), Fmp4Error> {
    let mut pos = traf.payload_offset as usize;
    let limit = traf.end() as usize;
    let mut boxes = 0usize;
    while let Some(b) = read_box_at(data, pos, limit)? {
        boxes += 1;
        if boxes > MAX_TRACK_CHILDREN {
            return Err(invalid("too many boxes in traf"));
        }
        match &b.typ {
            b"tfhd" => {
                let p = b.payload(data);
                if p.len() >= 8 && frag.track_id.is_none() {
                    frag.track_id = Some(be32(&p[4..8]));
                }
            }
            b"tfdt" => {
                let p = b.payload(data);
                if frag.base_media_decode_time.is_none() {
                    frag.base_media_decode_time = Some(parse_tfdt(p)?);
                }
            }
            _ => {}
        }
        pos = b.end() as usize;
    }
    Ok(())
}

/// `tfdt`: base media decode time (version 0 = 32-bit, 1 = 64-bit).
fn parse_tfdt(payload: &[u8]) -> Result<u64, Fmp4Error> {
    let (version, b) = full_box(payload)?;
    match version {
        0 => Ok(be32(take(b, 4)?) as u64),
        1 => Ok(be64(take(b, 8)?)),
        v => Err(invalid(format!("unsupported tfdt version {v}"))),
    }
}

// ---------------------------------------------------------------------------
// Classification
// ---------------------------------------------------------------------------

/// What kind of media segment a body or URI is (W248A).
///
/// [`super::SegmentKind`] answers the ORB question "media / non-media /
/// unknown" and is deliberately left at those three buckets: `crates/cdp`
/// matches it exhaustively (`dispatch.rs`), and this crate must not force
/// a change there. This enum answers the *next* question a media
/// destination raises — "which container, and is it an init segment or a
/// media fragment?" — which is what a media range request needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaSegmentKind {
    /// ISO-BMFF initialization segment (`ftyp` + `moov`, no `moof`).
    Fmp4Init,
    /// ISO-BMFF media segment / fragment (`moof`, usually with `mdat`).
    Fmp4,
    /// MPEG-2 transport stream (`.ts`).
    Ts,
    /// EBML family — WebM / Matroska.
    Webm,
    /// A raw audio codec/container (MP3, ADTS/AAC, Ogg, FLAC, WAVE/RF64,
    /// AVI, AMR, AIFF, AU, CAF).
    Audio,
    /// Media, but not a container this module models (MPEG program
    /// stream, ASF/WMV, …).
    OtherMedia,
    /// A known non-media payload (HTML, JSON, image, PDF, ZIP, …).
    NonMedia,
    /// Unrecognized — the caller must decide.
    Unknown,
}

impl MediaSegmentKind {
    /// Stable lowercase label, for logs and host-fn verdicts.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fmp4Init => "fmp4-init",
            Self::Fmp4 => "fmp4",
            Self::Ts => "mpegts",
            Self::Webm => "webm",
            Self::Audio => "audio",
            Self::OtherMedia => "media",
            Self::NonMedia => "nonmedia",
            Self::Unknown => "unknown",
        }
    }

    /// Whether the segment is a media payload at all (the ORB question).
    pub fn is_media(self) -> bool {
        !matches!(self, Self::NonMedia | Self::Unknown)
    }

    /// Whether the segment is MP4/fMP4 (init or media fragment).
    pub fn is_fmp4(self) -> bool {
        matches!(self, Self::Fmp4 | Self::Fmp4Init)
    }
}

impl std::fmt::Display for MediaSegmentKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Classify raw segment bytes for a media destination (W248A).
///
/// Content sniffing, in the same spirit as
/// [`super::classify_segment_bytes`] but container-aware: an ISO-BMFF
/// signature is parsed to separate an initialization segment
/// ([`MediaSegmentKind::Fmp4Init`]) from a media fragment
/// ([`MediaSegmentKind::Fmp4`]); a signature that is ISO-BMFF-shaped but
/// unparseable still classifies as [`MediaSegmentKind::Fmp4`] (it *is* an
/// MP4 family stream, just truncated or corrupt). Everything else falls
/// back to the existing media / non-media sniffing.
///
/// The container magics recognized here, in check order:
///
/// | family | signature | kind |
/// |---|---|---|
/// | ISO-BMFF | box type at offset 4 | `Fmp4Init` / `Fmp4` |
/// | MPEG-TS | `0x47` at 0/188/376 (≥ 1 full packet) | `Ts` |
/// | M2TS/BDAV | `0x47` at 4/196/388 (192-byte packets) | `Ts` |
/// | EBML (WebM/Matroska) | `1A 45 DF A3` | `Webm` |
/// | MPEG program stream | `00 00 01 BA` | `OtherMedia` |
/// | ASF/WMV/WMA | `30 26 B2 75` | `OtherMedia` |
/// | MP3 | `ID3` or an `FF Ex` frame sync | `Audio` |
/// | ADTS/AAC | `FF F1` / `FF F9` (the `FF Ex` sync) | `Audio` |
/// | Ogg/FLAC/AMR/AIFF/AU/CAF/RF64 | family magics | `Audio` |
/// | RIFF WAVE/AVI | `RIFF`…`WAVE`/`AVI ` | `Audio` |
/// | UTF-16 text | `FF FE` / `FE FF` BOM | `NonMedia` |
/// | anything else | [`super::classify_segment_bytes`] | mapped |
pub fn classify_media_segment(bytes: &[u8]) -> MediaSegmentKind {
    if bytes.is_empty() {
        return MediaSegmentKind::Unknown;
    }
    // ISO-BMFF: a 32-bit box size then a box type at offset 4.
    if bytes.len() >= 8 {
        let fourcc: [u8; 4] = bytes[4..8].try_into().expect("4 bytes");
        if is_isobmff_box_type(&fourcc) {
            return match parse_fmp4(bytes) {
                Ok(seg) if seg.is_init() => MediaSegmentKind::Fmp4Init,
                Ok(_) => MediaSegmentKind::Fmp4,
                Err(_) => MediaSegmentKind::Fmp4,
            };
        }
    }
    // MPEG-TS: 0x47 sync byte at 0, and (when present) at 188/376.
    // At least one full 188-byte packet must be present: a bare 0x47 is
    // also the first byte of plenty of plain-text bodies ("GET …",
    // "Gateway timeout"), and those are not transport streams.
    if bytes.len() >= 188
        && bytes[0] == 0x47
        && (bytes.len() < 189 || bytes[188] == 0x47)
        && (bytes.len() < 377 || bytes[376] == 0x47)
    {
        return MediaSegmentKind::Ts;
    }
    // M2TS / BDAV (Blu-ray): 192-byte packets — a 4-byte timestamp then
    // the same 0x47 sync at 4/196/388.
    if bytes.len() >= 192
        && bytes[4] == 0x47
        && (bytes.len() < 197 || bytes[196] == 0x47)
        && (bytes.len() < 389 || bytes[388] == 0x47)
    {
        return MediaSegmentKind::Ts;
    }
    // EBML (WebM / Matroska).
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return MediaSegmentKind::Webm;
    }
    // MPEG program stream (`.mpg` / `.vob` VOD): pack start code.
    if bytes.starts_with(&[0x00, 0x00, 0x01, 0xBA]) {
        return MediaSegmentKind::OtherMedia;
    }
    // ASF / WMV / WMA: header object GUID.
    if bytes.starts_with(&[0x30, 0x26, 0xB2, 0x75]) {
        return MediaSegmentKind::OtherMedia;
    }
    // MP3 (ID3v2 or a frame sync, which also covers ADTS AAC).
    if bytes.starts_with(b"ID3") {
        return MediaSegmentKind::Audio;
    }
    // UTF-16 text BOM. Must precede the frame-sync check: 0xFFFE and
    // 0xFEFF both satisfy the `FF Ex` MPEG sync mask, but they are text,
    // not audio.
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        return MediaSegmentKind::NonMedia;
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0 {
        return MediaSegmentKind::Audio;
    }
    // Ogg / FLAC / AMR / AU / CAF.
    if bytes.starts_with(b"OggS")
        || bytes.starts_with(b"fLaC")
        || bytes.starts_with(b"#!AMR\n")
        || bytes.starts_with(b"#!AMR-WB\n")
        || bytes.starts_with(b".snd")
        || bytes.starts_with(b"caff")
    {
        return MediaSegmentKind::Audio;
    }
    // RIFF (WAVE, AVI) and its RF64 large-file successor.
    if bytes.len() >= 12
        && (bytes.starts_with(b"RIFF") || bytes.starts_with(b"RF64"))
        && matches!(&bytes[8..12], b"WAVE" | b"AVI ")
    {
        return MediaSegmentKind::Audio;
    }
    // AIFF / AIFF-C (`FORM` … `AIFF`/`AIFC`).
    if bytes.len() >= 12
        && bytes.starts_with(b"FORM")
        && matches!(&bytes[8..12], b"AIFF" | b"AIFC")
    {
        return MediaSegmentKind::Audio;
    }
    match super::classify_segment_bytes(bytes) {
        super::SegmentKind::Media => MediaSegmentKind::OtherMedia,
        super::SegmentKind::NonMedia => MediaSegmentKind::NonMedia,
        super::SegmentKind::Unknown => MediaSegmentKind::Unknown,
    }
}

/// Classify a segment URI for a media destination (W248A).
///
/// Extension-based, the URI-shaped counterpart of
/// [`classify_media_segment`]. A URI cannot tell an init segment from a
/// media fragment, so every MP4-family extension maps to
/// [`MediaSegmentKind::Fmp4`]; use [`classify_media_segment`] on the
/// fetched bytes for that distinction. Extensions this module does not
/// model as a container (ASF/WMV, MPEG-PS, DV, …) map to
/// [`MediaSegmentKind::OtherMedia`] — media, but not a modeled
/// container — and playlist extensions (`.m3u8`) map to
/// [`MediaSegmentKind::NonMedia`], because a playlist is not a segment.
pub fn classify_media_segment_uri(uri: &str) -> MediaSegmentKind {
    let path = uri.split(['?', '#']).next().unwrap_or(uri);
    let ext = match path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
    {
        Some((_, ext)) if !ext.is_empty() => ext.to_ascii_lowercase(),
        _ => return MediaSegmentKind::Unknown,
    };
    const FMP4: &[&str] = &[
        "mp4", "m4s", "m4v", "m4a", "m4b", "m4p", "mov", "cmfv", "cmfa", "ismv", "ismt", "heic",
        "heif", "3gp", "3g2",
    ];
    const TS: &[&str] = &["ts", "m2ts", "mts", "tts"];
    const WEBM: &[&str] = &["webm", "mkv", "mka", "mk3d"];
    const AUDIO: &[&str] = &[
        "mp3", "aac", "adts", "opus", "ogg", "oga", "ogv", "ogx", "weba", "flac", "wav", "amr",
        "aif", "aiff", "aifc", "caf", "snd", "au",
    ];
    // Media containers this module does not model — still media, so a
    // media destination must not treat them as non-media payloads.
    // (`.mpeg`/`.mpg`/`.mpv`/`.264`/`.h264`/`.265`/`.h265` already map
    // here through the `classify_segment_uri` fallback.)
    const OTHER_MEDIA: &[&str] = &["asf", "wma", "wmv", "vob", "m2v", "dv"];
    // A playlist is not a segment.
    const NON_MEDIA: &[&str] = &["m3u8", "m3u"];
    if FMP4.contains(&ext.as_str()) {
        MediaSegmentKind::Fmp4
    } else if TS.contains(&ext.as_str()) {
        MediaSegmentKind::Ts
    } else if WEBM.contains(&ext.as_str()) {
        MediaSegmentKind::Webm
    } else if AUDIO.contains(&ext.as_str()) {
        MediaSegmentKind::Audio
    } else if OTHER_MEDIA.contains(&ext.as_str()) {
        MediaSegmentKind::OtherMedia
    } else if NON_MEDIA.contains(&ext.as_str()) {
        MediaSegmentKind::NonMedia
    } else {
        match super::classify_segment_uri(uri) {
            super::SegmentKind::Media => MediaSegmentKind::OtherMedia,
            super::SegmentKind::NonMedia => MediaSegmentKind::NonMedia,
            super::SegmentKind::Unknown => MediaSegmentKind::Unknown,
        }
    }
}

/// Whether `bytes` is an MP4/fMP4 segment (init or media fragment) — the
/// one-line form of the ORB carve-out question W234A left open.
pub fn is_fmp4_segment(bytes: &[u8]) -> bool {
    classify_media_segment(bytes).is_fmp4()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// One ISOBMFF box: 32-bit size + fourcc + payload.
    fn bx(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(8 + payload.len());
        v.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        v.extend_from_slice(typ);
        v.extend_from_slice(payload);
        v
    }

    /// A full-box payload: version + 3 flag bytes + body.
    fn full(version: u8, body: &[u8]) -> Vec<u8> {
        let mut v = vec![version, 0, 0, 0];
        v.extend_from_slice(body);
        v
    }

    fn u32b(v: u32) -> [u8; 4] {
        v.to_be_bytes()
    }

    fn u16b(v: u16) -> [u8; 2] {
        v.to_be_bytes()
    }

    /// `ftyp`/`styp` payload: major brand, minor version, compatible brands.
    fn brands(major: &[u8; 4], compat: &[&[u8; 4]]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(major);
        v.extend_from_slice(&u32b(0));
        for c in compat {
            v.extend_from_slice(*c);
        }
        v
    }

    /// `mvhd` v0 body: timescale + duration in a realistic 96-byte layout.
    fn mvhd_v0(timescale: u32, duration: u32) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&u32b(0)); // creation
        b.extend_from_slice(&u32b(0)); // modification
        b.extend_from_slice(&u32b(timescale));
        b.extend_from_slice(&u32b(duration));
        b.extend_from_slice(&u32b(0x0001_0000)); // rate
        b.extend_from_slice(&u16b(0x0100)); // volume
        b.extend_from_slice(&u16b(0)); // reserved
        b.extend_from_slice(&[0u8; 8]); // reserved
        b.extend_from_slice(&[0u8; 36]); // matrix
        b.extend_from_slice(&[0u8; 24]); // pre_defined
        b.extend_from_slice(&u32b(2)); // next_track_id
        full(0, &b)
    }

    /// `tkhd` v0 body: track id + 16.16 width/height.
    fn tkhd_v0(track_id: u32, width: u32, height: u32) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&u32b(0)); // creation
        b.extend_from_slice(&u32b(0)); // modification
        b.extend_from_slice(&u32b(track_id));
        b.extend_from_slice(&u32b(0)); // reserved
        b.extend_from_slice(&u32b(0)); // duration
        b.extend_from_slice(&[0u8; 8]); // reserved
        b.extend_from_slice(&u16b(0)); // layer
        b.extend_from_slice(&u16b(0)); // alternate_group
        b.extend_from_slice(&u16b(0)); // volume
        b.extend_from_slice(&u16b(0)); // reserved
        b.extend_from_slice(&[0u8; 36]); // matrix
        b.extend_from_slice(&u32b(width << 16));
        b.extend_from_slice(&u32b(height << 16));
        full(0, &b)
    }

    /// `hdlr` body for one handler type.
    fn hdlr(handler: &[u8; 4]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&u32b(0)); // pre_defined
        b.extend_from_slice(handler);
        b.extend_from_slice(&[0u8; 12]); // reserved
        b.push(0); // name (empty, NUL-terminated)
        full(0, &b)
    }

    /// `stsd` body with one sample entry of the given fourcc.
    fn stsd(fourcc: &[u8; 4]) -> Vec<u8> {
        let mut entry = Vec::new();
        entry.extend_from_slice(&u32b(16)); // entry size
        entry.extend_from_slice(fourcc);
        entry.extend_from_slice(&[0u8; 6]); // reserved
        entry.extend_from_slice(&u16b(1)); // data_reference_index
        let mut b = Vec::new();
        b.extend_from_slice(&u32b(1)); // entry_count
        b.extend_from_slice(&entry);
        full(0, &b)
    }

    /// A realistic fMP4 initialization segment: ftyp + moov(mvhd, trak).
    fn init_segment() -> Vec<u8> {
        let minf = bx(b"minf", &bx(b"stbl", &bx(b"stsd", &stsd(b"avc1"))));
        let mdia = bx(
            b"mdia",
            &[bx(b"hdlr", &hdlr(b"vide")).as_slice(), &minf].concat(),
        );
        let trak = bx(
            b"trak",
            &[bx(b"tkhd", &tkhd_v0(1, 1280, 720)).as_slice(), &mdia].concat(),
        );
        let moov = bx(
            b"moov",
            &[bx(b"mvhd", &mvhd_v0(1000, 6000)).as_slice(), &trak].concat(),
        );
        let mut v = bx(b"ftyp", &brands(b"isom", &[b"isom", b"iso2", b"mp41"]));
        v.extend_from_slice(&moov);
        v
    }

    /// A realistic fMP4 media segment: styp + moof(mfhd, traf(tfhd, tfdt))
    /// + mdat.
    fn media_segment() -> Vec<u8> {
        let traf = bx(
            b"traf",
            &[
                bx(b"tfhd", &full(0, &u32b(1))).as_slice(),
                &bx(b"tfdt", &full(1, &1000u64.to_be_bytes())),
            ]
            .concat(),
        );
        let moof = bx(
            b"moof",
            &[bx(b"mfhd", &full(0, &u32b(7))).as_slice(), traf.as_slice()].concat(),
        );
        let mut v = bx(b"styp", &brands(b"iso5", &[b"iso5", b"msdh"]));
        v.extend_from_slice(&moof);
        v.extend_from_slice(&bx(b"mdat", &[0u8; 16]));
        v
    }

    #[test]
    fn parses_an_initialization_segment() {
        let data = init_segment();
        let seg = parse_fmp4(&data).unwrap();
        assert_eq!(seg.len, data.len() as u64);
        assert!(seg.is_init());
        assert!(!seg.is_media());
        assert_eq!(seg.major_brand, Some(*b"isom"));
        assert_eq!(seg.compatible_brands, vec![*b"isom", *b"iso2", *b"mp41"]);
        assert_eq!(seg.timescale, Some(1000));
        assert_eq!(seg.duration_units, Some(6000));
        assert!((seg.duration_secs().unwrap() - 6.0).abs() < 1e-9);
        assert_eq!(seg.tracks.len(), 1);
        let t = &seg.tracks[0];
        assert_eq!(t.track_id, 1);
        assert_eq!(t.handler, *b"vide");
        assert_eq!(t.width, 1280);
        assert_eq!(t.height, 720);
        assert_eq!(t.codec, Some(*b"avc1"));
        assert_eq!(seg.codec().as_deref(), Some("avc1"));
        assert!(seg.fragments.is_empty());
        assert!(seg.mdat.is_empty());
    }

    #[test]
    fn parses_a_media_segment() {
        let data = media_segment();
        let seg = parse_fmp4(&data).unwrap();
        assert!(seg.is_media());
        assert!(!seg.is_init());
        assert_eq!(seg.major_brand, Some(*b"iso5"));
        assert!(seg.moov.is_none());
        assert_eq!(seg.fragments.len(), 1);
        let f = &seg.fragments[0];
        assert_eq!(f.sequence, Some(7));
        assert_eq!(f.track_id, Some(1));
        assert_eq!(f.base_media_decode_time, Some(1000));
        assert!(f.mdat.is_some());
        assert_eq!(seg.mdat.len(), 1);
        // The fragment range covers moof … end of mdat.
        let moof = f.moof;
        let mdat = f.mdat.unwrap();
        assert_eq!(
            f.range(),
            ByteRange::new(moof.offset, mdat.end() - 1).unwrap()
        );
    }

    #[test]
    fn scan_fmp4_boxes_reports_absolute_offsets() {
        let data = media_segment();
        let boxes = scan_fmp4_boxes(&data).unwrap();
        assert_eq!(boxes.len(), 3);
        assert_eq!(boxes[0].type_str(), "styp");
        assert_eq!(boxes[1].type_str(), "moof");
        assert_eq!(boxes[2].type_str(), "mdat");
        assert_eq!(boxes[0].offset, 0);
        assert_eq!(boxes[0].payload_offset, 8);
        assert_eq!(boxes[0].payload_len, boxes[0].size - 8);
        assert_eq!(boxes[1].offset, boxes[0].end());
        assert_eq!(boxes[2].offset, boxes[1].end());
        assert_eq!(boxes[2].end(), data.len() as u64);
        assert!(boxes[0].is(b"styp"));
        assert_eq!(boxes[0].fourcc(), b"styp");
    }

    #[test]
    fn reads_64_bit_box_sizes() {
        let payload = [0u8; 24];
        let mut v = Vec::new();
        v.extend_from_slice(&1u32.to_be_bytes()); // size == 1 → largesize
        v.extend_from_slice(b"free");
        v.extend_from_slice(&((16 + payload.len()) as u64).to_be_bytes());
        v.extend_from_slice(&payload);
        let boxes = scan_fmp4_boxes(&v).unwrap();
        assert_eq!(boxes.len(), 1);
        assert_eq!(boxes[0].size, (16 + payload.len()) as u64);
        assert_eq!(boxes[0].payload_offset, 16);
        assert_eq!(boxes[0].payload_len, payload.len() as u64);
    }

    #[test]
    fn zero_size_box_runs_to_the_end_of_the_scope() {
        // `moov` with size 0 swallows the rest of the buffer; the child
        // scan is bounded by the parent, not the file.
        let mut inner = Vec::new();
        inner.extend_from_slice(&bx(b"mvhd", &mvhd_v0(1000, 6000)));
        let mut v = bx(b"ftyp", &brands(b"isom", &[b"isom"]));
        v.extend_from_slice(&0u32.to_be_bytes());
        v.extend_from_slice(b"moov");
        v.extend_from_slice(&inner);
        let boxes = scan_fmp4_boxes(&v).unwrap();
        assert_eq!(boxes.len(), 2);
        assert_eq!(boxes[1].size, (v.len() - boxes[0].size as usize) as u64);
        let seg = parse_fmp4(&v).unwrap();
        assert_eq!(seg.timescale, Some(1000));
    }

    #[test]
    fn truncated_box_is_a_typed_error() {
        let mut data = media_segment();
        data.truncate(data.len() - 4); // mdat now overruns the buffer
        let err = parse_fmp4(&data).unwrap_err();
        assert!(matches!(err, Fmp4Error::Truncated { .. }), "{err:?}");
    }

    #[test]
    fn a_box_smaller_than_its_header_is_invalid() {
        let mut v = Vec::new();
        v.extend_from_slice(&7u32.to_be_bytes());
        v.extend_from_slice(b"free");
        v.extend_from_slice(&[0u8; 8]);
        let err = scan_fmp4_boxes(&v).unwrap_err();
        assert!(matches!(err, Fmp4Error::Invalid { .. }), "{err:?}");
    }

    #[test]
    fn too_many_boxes_is_rejected() {
        let mut v = Vec::new();
        for _ in 0..(MAX_FMP4_BOXES + 1) {
            v.extend_from_slice(&bx(b"free", &[]));
        }
        let err = scan_fmp4_boxes(&v).unwrap_err();
        assert!(matches!(err, Fmp4Error::Invalid { .. }), "{err:?}");
    }

    #[test]
    fn non_isobmff_input_is_not_fmp4() {
        let err = parse_fmp4(b"not an mp4 file at all!!").unwrap_err();
        assert!(matches!(err, Fmp4Error::NotFmp4 { .. }), "{err:?}");
        assert!(!is_fmp4_segment(b"not an mp4 file at all!!"));
    }

    #[test]
    fn oversized_input_is_rejected() {
        let data = vec![0u8; MAX_FMP4_BYTES + 1];
        let err = parse_fmp4(&data).unwrap_err();
        assert!(matches!(err, Fmp4Error::TooLarge { .. }), "{err:?}");
    }

    #[test]
    fn compatible_brands_are_bounded() {
        let mut compat = Vec::new();
        for _ in 0..(MAX_FMP4_BRANDS * 2) {
            compat.push(*b"iso6");
        }
        let refs: Vec<&[u8; 4]> = compat.iter().collect();
        let data = bx(b"ftyp", &brands(b"isom", &refs));
        let seg = parse_fmp4(&data).unwrap();
        assert_eq!(seg.compatible_brands.len(), MAX_FMP4_BRANDS);
    }

    #[test]
    fn classifies_init_and_media_segments() {
        assert_eq!(
            classify_media_segment(&init_segment()),
            MediaSegmentKind::Fmp4Init
        );
        assert_eq!(
            classify_media_segment(&media_segment()),
            MediaSegmentKind::Fmp4
        );
        assert!(is_fmp4_segment(&init_segment()));
        assert!(is_fmp4_segment(&media_segment()));
        // ISO-BMFF-shaped but unparseable is still MP4 family.
        let mut broken = media_segment();
        broken.truncate(20);
        assert_eq!(classify_media_segment(&broken), MediaSegmentKind::Fmp4);
        // A bare `mdat`-only stream is neither init nor media, but is
        // still ISO-BMFF.
        let bare = bx(b"mdat", &[0u8; 8]);
        assert_eq!(classify_media_segment(&bare), MediaSegmentKind::Fmp4);
    }

    #[test]
    fn classifies_other_containers_and_non_media() {
        // MPEG-TS: sync byte at 0, 188 and 376.
        let ts = vec![0x47u8; 377];
        assert_eq!(classify_media_segment(&ts), MediaSegmentKind::Ts);
        // WebM / EBML.
        assert_eq!(
            classify_media_segment(&[0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x00, 0x00, 0x00]),
            MediaSegmentKind::Webm
        );
        // Audio.
        assert_eq!(
            classify_media_segment(b"ID3\x04\0\0\0\0\0\0"),
            MediaSegmentKind::Audio
        );
        assert_eq!(
            classify_media_segment(&[0xFF, 0xFB, 0x90, 0x00]),
            MediaSegmentKind::Audio
        );
        assert_eq!(
            classify_media_segment(b"OggS\0\0\0\0"),
            MediaSegmentKind::Audio
        );
        assert_eq!(
            classify_media_segment(b"fLaC\0\0\0\0"),
            MediaSegmentKind::Audio
        );
        let mut wave = b"RIFF".to_vec();
        wave.extend_from_slice(&u32b(36));
        wave.extend_from_slice(b"WAVE");
        assert_eq!(classify_media_segment(&wave), MediaSegmentKind::Audio);
        // Non-media and unknown.
        assert_eq!(
            classify_media_segment(b"<!doctype html>"),
            MediaSegmentKind::NonMedia
        );
        assert_eq!(
            classify_media_segment(b"{\"ok\":true}"),
            MediaSegmentKind::NonMedia
        );
        assert_eq!(classify_media_segment(b""), MediaSegmentKind::Unknown);
        assert_eq!(
            classify_media_segment(&[0xDE, 0xAD, 0xBE, 0xEF]),
            MediaSegmentKind::Unknown
        );
    }

    #[test]
    fn classifies_uri_extensions() {
        assert_eq!(
            classify_media_segment_uri("https://x/init.mp4"),
            MediaSegmentKind::Fmp4
        );
        assert_eq!(
            classify_media_segment_uri("https://x/seg.m4s?a=1"),
            MediaSegmentKind::Fmp4
        );
        assert_eq!(
            classify_media_segment_uri("https://x/seg.M4S#f"),
            MediaSegmentKind::Fmp4
        );
        assert_eq!(
            classify_media_segment_uri("https://x/seg.ts"),
            MediaSegmentKind::Ts
        );
        assert_eq!(
            classify_media_segment_uri("https://x/v.webm"),
            MediaSegmentKind::Webm
        );
        assert_eq!(
            classify_media_segment_uri("https://x/a.mp3"),
            MediaSegmentKind::Audio
        );
        assert_eq!(
            classify_media_segment_uri("https://x/a.json"),
            MediaSegmentKind::NonMedia
        );
        assert_eq!(
            classify_media_segment_uri("https://x/noext"),
            MediaSegmentKind::Unknown
        );
        assert_eq!(
            classify_media_segment_uri("https://x/seg.weirdext"),
            MediaSegmentKind::Unknown
        );
    }

    #[test]
    fn classifies_mpegts_sync_bytes() {
        // One full 188-byte packet.
        let mut one = vec![0u8; 188];
        one[0] = 0x47;
        assert_eq!(classify_media_segment(&one), MediaSegmentKind::Ts);
        // Two packets: sync corroborated at 188.
        let mut two = vec![0u8; 376];
        two[0] = 0x47;
        two[188] = 0x47;
        assert_eq!(classify_media_segment(&two), MediaSegmentKind::Ts);
        // M2TS / BDAV: 192-byte packets, sync at 4/196.
        let mut m2ts = vec![0u8; 384];
        m2ts[4] = 0x47;
        m2ts[196] = 0x47;
        assert_eq!(classify_media_segment(&m2ts), MediaSegmentKind::Ts);
        // A bare 0x47 ('G') is plain text, not a transport stream.
        assert_eq!(classify_media_segment(b"G"), MediaSegmentKind::Unknown);
        assert_eq!(
            classify_media_segment(b"GET /seg.ts HTTP/1.1"),
            MediaSegmentKind::Unknown
        );
        // A 187-byte body is not even one packet.
        let mut short = vec![0u8; 187];
        short[0] = 0x47;
        assert_eq!(classify_media_segment(&short), MediaSegmentKind::Unknown);
    }

    #[test]
    fn classifies_audio_codecs_and_containers() {
        // ADTS/AAC frame sync (0xFFF1 / 0xFFF9).
        assert_eq!(
            classify_media_segment(&[0xFF, 0xF1, 0x50, 0x80, 0x00, 0x1F, 0xFC]),
            MediaSegmentKind::Audio
        );
        assert_eq!(
            classify_media_segment(&[0xFF, 0xF9, 0x50, 0x80, 0x00, 0x1F, 0xFC]),
            MediaSegmentKind::Audio
        );
        // MP3 frame sync (0xFFFB) and ID3v2.
        assert_eq!(
            classify_media_segment(&[0xFF, 0xFB, 0x90, 0x00]),
            MediaSegmentKind::Audio
        );
        assert_eq!(
            classify_media_segment(b"ID3\x04\0\0\0\0\0\0"),
            MediaSegmentKind::Audio
        );
        // AMR / AMR-WB.
        assert_eq!(classify_media_segment(b"#!AMR\n"), MediaSegmentKind::Audio);
        assert_eq!(
            classify_media_segment(b"#!AMR-WB\n"),
            MediaSegmentKind::Audio
        );
        // AIFF / AIFF-C (`FORM` … `AIFF`/`AIFC`).
        let mut aiff = b"FORM".to_vec();
        aiff.extend_from_slice(&u32b(96));
        aiff.extend_from_slice(b"AIFF");
        assert_eq!(classify_media_segment(&aiff), MediaSegmentKind::Audio);
        let mut aifc = b"FORM".to_vec();
        aifc.extend_from_slice(&u32b(96));
        aifc.extend_from_slice(b"AIFC");
        assert_eq!(classify_media_segment(&aifc), MediaSegmentKind::Audio);
        // AU / CAF.
        assert_eq!(
            classify_media_segment(b".snd\x00\x00\x00\x18"),
            MediaSegmentKind::Audio
        );
        assert_eq!(
            classify_media_segment(b"caff\x00\x01\x00\x00"),
            MediaSegmentKind::Audio
        );
        // RF64 — the large-file successor of RIFF/WAVE.
        let mut rf64 = b"RF64".to_vec();
        rf64.extend_from_slice(&u32b(0xFFFF_FFFF));
        rf64.extend_from_slice(b"WAVE");
        assert_eq!(classify_media_segment(&rf64), MediaSegmentKind::Audio);
    }

    #[test]
    fn classifies_unmodeled_media_containers() {
        // MPEG program stream pack start code.
        assert_eq!(
            classify_media_segment(&[0x00, 0x00, 0x01, 0xBA, 0x44, 0x00, 0x04, 0x00]),
            MediaSegmentKind::OtherMedia
        );
        // ASF header object GUID.
        assert_eq!(
            classify_media_segment(&[0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11]),
            MediaSegmentKind::OtherMedia
        );
    }

    #[test]
    fn utf16_text_is_not_an_audio_frame_sync() {
        // 0xFFFE / 0xFEFF both satisfy the `FF Ex` MPEG sync mask; they
        // are UTF-16 text BOMs, not audio.
        assert_eq!(
            classify_media_segment(&[0xFF, 0xFE, 0x3C, 0x00, 0x68, 0x00]),
            MediaSegmentKind::NonMedia
        );
        assert_eq!(
            classify_media_segment(&[0xFE, 0xFF, 0x00, 0x3C, 0x00, 0x68]),
            MediaSegmentKind::NonMedia
        );
    }

    #[test]
    fn non_media_payloads_sniff_as_non_media() {
        assert_eq!(
            classify_media_segment(b"\x89PNG\r\n\x1a\n"),
            MediaSegmentKind::NonMedia
        );
        // JPEG's 0xFFD8FF must not read as an MPEG audio frame sync.
        assert_eq!(
            classify_media_segment(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10]),
            MediaSegmentKind::NonMedia
        );
        assert_eq!(
            classify_media_segment(&[0x1F, 0x8B, 0x08, 0x00]),
            MediaSegmentKind::NonMedia
        );
        assert_eq!(
            classify_media_segment(b"#EXTM3U\n#EXTINF:4,\n"),
            MediaSegmentKind::NonMedia
        );
        // RIFF/WEBP is an image, not audio.
        let mut webp = b"RIFF".to_vec();
        webp.extend_from_slice(&u32b(20));
        webp.extend_from_slice(b"WEBP");
        assert_eq!(classify_media_segment(&webp), MediaSegmentKind::NonMedia);
    }

    #[test]
    fn classifies_uri_extensions_for_every_family() {
        // EBML family.
        assert_eq!(
            classify_media_segment_uri("https://x/a.mka"),
            MediaSegmentKind::Webm
        );
        // MPEG-TS family.
        assert_eq!(
            classify_media_segment_uri("https://x/a.tts"),
            MediaSegmentKind::Ts
        );
        // Audio containers.
        for ext in ["amr", "aif", "aiff", "aifc", "caf", "snd", "au", "ogv", "weba"] {
            assert_eq!(
                classify_media_segment_uri(&format!("https://x/a.{ext}")),
                MediaSegmentKind::Audio,
                "extension .{ext}"
            );
        }
        // Media, but not a modeled container.
        for ext in ["asf", "wma", "wmv", "vob", "m2v", "dv", "mpg", "h264"] {
            assert_eq!(
                classify_media_segment_uri(&format!("https://x/v.{ext}")),
                MediaSegmentKind::OtherMedia,
                "extension .{ext}"
            );
        }
        // A playlist is not a segment.
        assert_eq!(
            classify_media_segment_uri("https://x/p.m3u8"),
            MediaSegmentKind::NonMedia
        );
        assert_eq!(
            classify_media_segment_uri("https://x/p.m3u"),
            MediaSegmentKind::NonMedia
        );
    }

    #[test]
    fn segment_kind_labels_and_predicates() {
        assert_eq!(MediaSegmentKind::Fmp4Init.as_str(), "fmp4-init");
        assert_eq!(MediaSegmentKind::Fmp4.to_string(), "fmp4");
        assert_eq!(MediaSegmentKind::Ts.as_str(), "mpegts");
        assert_eq!(MediaSegmentKind::OtherMedia.as_str(), "media");
        assert!(MediaSegmentKind::Fmp4Init.is_media());
        assert!(MediaSegmentKind::Fmp4.is_fmp4());
        assert!(!MediaSegmentKind::Ts.is_fmp4());
        assert!(!MediaSegmentKind::NonMedia.is_media());
        assert!(!MediaSegmentKind::Unknown.is_media());
    }

    #[test]
    fn byte_range_parses_header_forms() {
        assert_eq!(
            ByteRangeSpec::parse("bytes=0-1023"),
            Some(ByteRangeSpec::From {
                first: 0,
                last: Some(1023)
            })
        );
        assert_eq!(
            ByteRangeSpec::parse("bytes=500-"),
            Some(ByteRangeSpec::From {
                first: 500,
                last: None
            })
        );
        assert_eq!(
            ByteRangeSpec::parse("bytes=-500"),
            Some(ByteRangeSpec::Suffix { length: 500 })
        );
        assert_eq!(
            ByteRangeSpec::parse("bytes= 0-99 "),
            ByteRangeSpec::parse("bytes=0-99")
        );
        // Rejected: wrong unit, inverted, empty, zero-length suffix, junk.
        assert_eq!(ByteRangeSpec::parse("items=0-99"), None);
        assert_eq!(ByteRangeSpec::parse("bytes=99-0"), None);
        assert_eq!(ByteRangeSpec::parse("bytes="), None);
        assert_eq!(ByteRangeSpec::parse("bytes=-0"), None);
        assert_eq!(ByteRangeSpec::parse("bytes=abc"), None);
        assert_eq!(ByteRangeSpec::parse("0-99"), None);
    }

    #[test]
    fn byte_range_resolves_against_a_total_length() {
        let total = 4096u64;
        assert_eq!(
            ByteRangeSpec::parse_and_resolve("bytes=0-1023", total),
            Some(ByteRange::new(0, 1023).unwrap())
        );
        // Open-ended clamps to the last byte.
        assert_eq!(
            ByteRangeSpec::parse_and_resolve("bytes=4000-", total),
            Some(ByteRange::new(4000, 4095).unwrap())
        );
        // Suffix resolves to the final n bytes.
        assert_eq!(
            ByteRangeSpec::parse_and_resolve("bytes=-100", total),
            Some(ByteRange::new(3996, 4095).unwrap())
        );
        // Past the end clamps down.
        assert_eq!(
            ByteRangeSpec::parse_and_resolve("bytes=4000-99999", total),
            Some(ByteRange::new(4000, 4095).unwrap())
        );
        // Starting past the end is unsatisfiable (416).
        assert_eq!(ByteRangeSpec::parse_and_resolve("bytes=4096-", total), None);
        assert_eq!(
            ByteRangeSpec::parse_and_resolve("bytes=99999-", total),
            None
        );
        assert_eq!(ByteRangeSpec::parse_and_resolve("bytes=-100", 0), None);
    }

    #[test]
    fn byte_range_arithmetic() {
        let r = ByteRange::new(100, 199).unwrap();
        assert_eq!(r.len(), 100);
        assert_eq!(r.end_exclusive(), 200);
        assert!(r.contains(100));
        assert!(r.contains(199));
        assert!(!r.contains(200));
        assert_eq!(ByteRange::new(199, 100), None);
        assert_eq!(r.to_header(), "bytes=100-199");
        let other = ByteRange::new(150, 249).unwrap();
        assert!(r.overlaps(&other));
        assert_eq!(
            r.intersection(&other),
            Some(ByteRange::new(150, 199).unwrap())
        );
        assert!(!r.overlaps(&ByteRange::new(200, 299).unwrap()));
        assert_eq!(r.intersection(&ByteRange::new(200, 299).unwrap()), None);
        // clamped_to on an empty body is unsatisfiable.
        assert_eq!(r.clamped_to(0), None);
        assert_eq!(r.clamped_to(150), Some(ByteRange::new(100, 149).unwrap()));
        assert_eq!(r.clamped_to(1000), Some(r));
    }

    #[test]
    fn content_range_round_trips() {
        let cr = ContentRange {
            range: ByteRange::new(0, 1023).unwrap(),
            complete_length: 4096,
        };
        assert_eq!(cr.to_header(), "bytes 0-1023/4096");
        assert_eq!(ContentRange::parse("bytes 0-1023/4096"), Some(cr));
        assert!(!cr.is_complete());
        let whole = ContentRange {
            range: ByteRange::new(0, 4095).unwrap(),
            complete_length: 4096,
        };
        assert!(whole.is_complete());
        assert_eq!(ContentRange::parse("bytes 0-4095/4096"), Some(whole));
        // The 416 form carries no range.
        assert_eq!(ContentRange::parse("bytes */4096"), None);
        // A range that overruns the complete length is malformed.
        assert_eq!(ContentRange::parse("bytes 0-4096/4096"), None);
        assert_eq!(ContentRange::parse("items 0-1/2"), None);
        assert_eq!(ContentRange::parse("garbage"), None);
    }

    #[test]
    fn segment_ranges_cover_init_and_fragments() {
        let init = init_segment();
        let seg = parse_fmp4(&init).unwrap();
        let ranges = seg.segment_ranges();
        assert!(!ranges.is_empty());
        assert_eq!(
            ranges.init,
            Some(ByteRange::new(0, init.len() as u64 - 1).unwrap())
        );
        assert!(ranges.fragments.is_empty());
        assert_eq!(ranges.covered_bytes(), init.len() as u64);
        assert!(ranges.covers(ByteRange::new(0, 8).unwrap()));
        assert!(!ranges.overlaps(ByteRange::new(init.len() as u64, init.len() as u64 + 8).unwrap()));

        // Two fragments: each range covers its own moof … mdat.
        let mut data = media_segment();
        data.extend_from_slice(&media_segment());
        let seg = parse_fmp4(&data).unwrap();
        assert_eq!(seg.fragments.len(), 2);
        let ranges = seg.segment_ranges();
        assert_eq!(ranges.fragments.len(), 2);
        assert!(ranges.init.is_none());
        // The `styp` boxes are not media-bearing, so the covered bytes are
        // the two fragment ranges, not the whole buffer.
        let expected: u64 = seg.fragments.iter().map(|f| f.range().len()).sum();
        assert_eq!(ranges.covered_bytes(), expected);
        assert!(expected < data.len() as u64);
        assert!(ranges.fragments[0].end < ranges.fragments[1].start);
        assert!(ranges.covers(ranges.fragments[1]));
        assert!(!ranges.covers(ByteRange::new(0, 1).unwrap()));
    }

    #[test]
    fn a_fragment_without_mdat_still_has_a_range() {
        let traf = bx(b"traf", &bx(b"tfhd", &full(0, &u32b(1))));
        let moof = bx(b"moof", &traf);
        let seg = parse_fmp4(&moof).unwrap();
        assert_eq!(seg.fragments.len(), 1);
        assert!(seg.fragments[0].mdat.is_none());
        assert_eq!(
            seg.fragments[0].range(),
            ByteRange::new(0, moof.len() as u64 - 1).unwrap()
        );
    }

    #[test]
    fn audio_tracks_and_missing_geometry_are_reported() {
        // soun handler, no tkhd geometry (a 0x0 audio track is normal).
        let minf = bx(b"minf", &bx(b"stbl", &bx(b"stsd", &stsd(b"mp4a"))));
        let mdia = bx(
            b"mdia",
            &[bx(b"hdlr", &hdlr(b"soun")).as_slice(), &minf].concat(),
        );
        let trak = bx(b"trak", &mdia);
        let moov = bx(
            b"moov",
            &[bx(b"mvhd", &mvhd_v0(48000, 48000)).as_slice(), &trak].concat(),
        );
        let seg = parse_fmp4(&moov).unwrap();
        assert_eq!(seg.tracks.len(), 1);
        let t = &seg.tracks[0];
        assert_eq!(t.handler, *b"soun");
        assert_eq!(t.codec, Some(*b"mp4a"));
        assert_eq!(t.width, 0);
        assert_eq!(t.height, 0);
        assert!(seg.video_track().is_none());
        assert!(seg.audio_track().is_some());
        assert!(seg.codec().is_none());
        // No mvhd → no duration.
        let seg2 = parse_fmp4(&bx(b"moov", &trak)).unwrap();
        assert_eq!(seg2.duration_secs(), None);
        assert_eq!(seg2.timescale, None);
    }

    #[test]
    fn mvhd_version_1_durations_are_read() {
        let mut b = Vec::new();
        b.extend_from_slice(&0u64.to_be_bytes()); // creation
        b.extend_from_slice(&0u64.to_be_bytes()); // modification
        b.extend_from_slice(&u32b(90000));
        b.extend_from_slice(&900_000u64.to_be_bytes()); // duration
        let moov = bx(b"moov", &bx(b"mvhd", &full(1, &b)));
        let seg = parse_fmp4(&moov).unwrap();
        assert_eq!(seg.timescale, Some(90000));
        assert_eq!(seg.duration_units, Some(900_000));
        assert!((seg.duration_secs().unwrap() - 10.0).abs() < 1e-9);
    }

    #[test]
    fn hostile_inputs_never_panic() {
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            vec![0],
            vec![0, 0, 0, 0],
            vec![0, 0, 0, 8, b'f', b't', b'y', b'p'],
            vec![0xFF; 64],
            vec![0, 0, 0, 1, b'f', b't', b'y', b'p'], // largesize header, no largesize
            bx(b"ftyp", &[]),                         // ftyp with no brands
            bx(b"moov", &[]),                         // empty moov
            bx(b"moof", &bx(b"traf", &bx(b"tfdt", &[]))), // tfdt with no body
            bx(b"moov", &bx(b"mvhd", &full(9, &[0u8; 32]))), // bad mvhd version
        ];
        for case in cases {
            // Neither call may panic; both must return a typed answer.
            let _ = parse_fmp4(&case);
            let _ = scan_fmp4_boxes(&case);
            let _ = classify_media_segment(&case);
        }
        // A 4-byte ftyp header with no brands is a typed truncation.
        assert!(matches!(
            parse_fmp4(&[0, 0, 0, 8, b'f', b't', b'y', b'p']).unwrap_err(),
            Fmp4Error::Truncated { .. }
        ));
    }

    #[test]
    fn box_payload_slices_are_bounded() {
        let data = media_segment();
        let boxes = scan_fmp4_boxes(&data).unwrap();
        let mdat = boxes.iter().find(|b| b.is(b"mdat")).unwrap();
        assert_eq!(mdat.payload(&data).len(), 16);
        // A hand-built header pointing outside the data yields an empty
        // slice instead of panicking.
        let bogus = Fmp4Box {
            offset: 0,
            size: 8,
            typ: *b"mdat",
            payload_offset: 1 << 40,
            payload_len: 1 << 40,
        };
        assert!(bogus.payload(&data).is_empty());
        assert_eq!(bogus.end(), 8);
    }

    #[test]
    fn fourcc_string_replaces_unprintable_bytes() {
        assert_eq!(fourcc_string(b"moov"), "moov");
        assert_eq!(fourcc_string(b"avc1"), "avc1");
        assert_eq!(fourcc_string(&[0, 1, 0xFF, b'a']), "???a");
        assert_eq!(fourcc_string(&[0x20, 0x7E, b'0', b'z']), "?~0z");
    }
}
