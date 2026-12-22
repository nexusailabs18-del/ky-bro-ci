//! `canPlayType()` support — MIME essence + `codecs` parameter parsing
//! (KYVELIX-W236A).
//!
//! The HTML spec's `HTMLMediaElement.canPlayType(type)` answers with one of
//! three strings: `"probably"`, `"maybe"` or `""`. This module is the
//! engine-side half of that answer for the container families the media
//! pipeline can actually play:
//!
//! | family | MIME essences | container probe |
//! |--------|---------------|-----------------|
//! | HLS    | `application/vnd.apple.mpegurl`, `application/x-mpegurl`, `application/mpegurl`, `audio/mpegurl`, `audio/x-mpegurl` | [`crate::video::parse_playlist`] |
//! | MP4    | `video/mp4`, `audio/mp4`, `application/mp4` | [`crate::video::probe_video`] (ISO-BMFF) |
//! | WebM   | `video/webm`, `audio/webm`, `application/webm` | [`crate::video::probe_video`] (EBML) |
//!
//! Everything else returns [`CanPlayType::Empty`] — the engine has no
//! opinion and the element must not claim support.
//!
//! ## Answer rules
//!
//! * **No `codecs` parameter** → [`CanPlayType::Maybe`] for a known family
//!   (the container is plausible but the codec is unknown).
//! * **All codecs in the parameter are supported** → [`CanPlayType::Probably`]
//!   for MP4/WebM. HLS stays [`CanPlayType::Maybe`] even then: a playlist is
//!   a manifest, not a media stream, so the engine can never be *sure* from
//!   the MIME type alone.
//! * **Any codec unsupported** → [`CanPlayType::Empty`].
//!
//! Codec tokens are matched case-insensitively on the part before the first
//! `.` (`avc1.42E01E` → `avc1`, `mp4a.40.2` → `mp4a`, `vp09.00.10.08` →
//! `vp09`), which is how RFC 6381 spells them.
//!
//! This is a *capability hint*, not a security boundary and not a fetch
//! decision: the actual bytes still go through [`crate::video::probe_video`]
//! / [`crate::video::parse_playlist`] before anything plays.

use std::fmt;

/// The three answers `canPlayType()` may give, as an enum so the CDP layer
/// can match on it and serialize with [`CanPlayType::as_str`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CanPlayType {
    /// The engine is confident it can play this (known family, all codecs
    /// supported). Serializes as `"probably"`.
    Probably,
    /// The engine might be able to play this (known family, codec unknown).
    /// Serializes as `"maybe"`.
    Maybe,
    /// The engine cannot play this (unknown family or unsupported codec).
    /// Serializes as `""`.
    Empty,
}

impl CanPlayType {
    /// The exact string `HTMLMediaElement.canPlayType()` returns.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Probably => "probably",
            Self::Maybe => "maybe",
            Self::Empty => "",
        }
    }

    /// True when the answer is not [`CanPlayType::Empty`] — i.e. the page
    /// may attempt playback.
    pub fn is_supported(self) -> bool {
        !matches!(self, Self::Empty)
    }
}

impl fmt::Display for CanPlayType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Codec tokens the MP4 (ISO-BMFF) pipeline can handle, matched on the
/// pre-`.` prefix of the RFC 6381 token.
const MP4_CODECS: &[&str] = &[
    "avc1", "avc3", // H.264/AVC
    "hev1", "hvc1", // HEVC
    "av01", // AV1
    "vp09", "vp8", // VP9/VP8 in MP4
    "mp4a", // AAC / MP3-in-MP4
    "opus", "flac", // Opus / FLAC in MP4
];

/// Codec tokens the WebM (EBML) pipeline can handle.
const WEBM_CODECS: &[&str] = &[
    "vp8", "vp9", "vp09", // VP8 / VP9
    "av01", // AV1
    "opus", "vorbis", "flac", // audio
];

/// HLS has no codec set of its own — the segments carry the codecs — so
/// the codec parameter is checked against the union of the segment
/// containers an HLS stream may legally carry (MPEG-TS and fMP4).
const HLS_CODECS: &[&str] = &[
    "avc1", "avc3", "hev1", "hvc1", "av01", "vp09", "vp8", // video
    "mp4a", "opus", "vorbis", "flac", "mp3", "ac-3", "ec-3", // audio
];

/// Which container family a MIME essence belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Hls,
    Mp4,
    WebM,
}

fn family_of(essence: &str) -> Option<Family> {
    match essence {
        "application/vnd.apple.mpegurl"
        | "application/vnd.apple.mpegurl.audio"
        | "application/mpegurl"
        | "application/x-mpegurl"
        | "audio/mpegurl"
        | "audio/x-mpegurl" => Some(Family::Hls),
        "video/mp4" | "audio/mp4" | "application/mp4" | "video/x-m4v" => Some(Family::Mp4),
        "video/webm" | "audio/webm" | "application/webm" => Some(Family::WebM),
        _ => None,
    }
}

/// Split a MIME parameter list on `;`, respecting quoted strings (a quoted
/// value may legally contain `;`).
fn split_params(params: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    for (i, b) in params.bytes().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b';' if !in_quotes => {
                out.push(params[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(params[start..].trim());
    out
}

/// Extract the `codecs` parameter (case-insensitive key), unquoting the
/// value. Returns `None` when absent; `Some(vec![])` when present but empty.
fn codecs_param(params: &str) -> Option<Vec<String>> {
    for part in split_params(params) {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("codecs") {
            continue;
        }
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value);
        return Some(
            value
                .split(',')
                .map(|c| c.trim().to_ascii_lowercase())
                .filter(|c| !c.is_empty())
                .collect(),
        );
    }
    None
}

/// Normalize an RFC 6381 codec token to the part before the first `.`.
fn codec_base(token: &str) -> &str {
    match token.find('.') {
        Some(i) => &token[..i],
        None => token,
    }
}

/// Answer `canPlayType(mime)` for the HLS/MP4/WebM families.
///
/// `mime` is the full `type` argument as passed by the page, e.g.
/// `video/mp4; codecs="avc1.42E01E, mp4a.40.2"`. Matching is
/// case-insensitive; unknown families and unsupported codecs yield
/// [`CanPlayType::Empty`].
pub fn can_play_type(mime: &str) -> CanPlayType {
    let mime = mime.trim();
    if mime.is_empty() {
        return CanPlayType::Empty;
    }
    // Split off the parameter list at the first ';' outside quotes. The
    // essence itself cannot contain ';', but a quoted parameter value
    // legally may, so scan with quote awareness.
    let mut split_at = None;
    let mut in_quotes = false;
    for (i, b) in mime.bytes().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b';' if !in_quotes => {
                split_at = Some(i);
                break;
            }
            _ => {}
        }
    }
    let (essence, params) = match split_at {
        Some(i) => (mime[..i].trim().to_ascii_lowercase(), &mime[i + 1..]),
        None => (mime.to_ascii_lowercase(), ""),
    };
    let Some(family) = family_of(&essence) else {
        return CanPlayType::Empty;
    };
    let supported: &[&str] = match family {
        Family::Hls => HLS_CODECS,
        Family::Mp4 => MP4_CODECS,
        Family::WebM => WEBM_CODECS,
    };
    match codecs_param(params) {
        // No codecs parameter (or an empty one): the container is plausible
        // but the codec is unknown.
        None => CanPlayType::Maybe,
        Some(codecs) if codecs.is_empty() => CanPlayType::Maybe,
        Some(codecs) => {
            let all_supported = codecs
                .iter()
                .all(|c| supported.contains(&codec_base(c)));
            if !all_supported {
                return CanPlayType::Empty;
            }
            match family {
                // A playlist is a manifest, never a guarantee.
                Family::Hls => CanPlayType::Maybe,
                Family::Mp4 | Family::WebM => CanPlayType::Probably,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hls_family_is_maybe() {
        for mime in [
            "application/vnd.apple.mpegurl",
            "application/x-mpegurl",
            "application/mpegurl",
            "audio/mpegurl",
            "audio/x-mpegurl",
            "APPLICATION/VND.APPLE.MPEGURL",
            "application/vnd.apple.mpegurl; codecs=\"avc1.42E01E, mp4a.40.2\"",
        ] {
            assert_eq!(can_play_type(mime), CanPlayType::Maybe, "{mime}");
        }
    }

    #[test]
    fn hls_with_unsupported_codec_is_empty() {
        assert_eq!(
            can_play_type("application/vnd.apple.mpegurl; codecs=\"theora\""),
            CanPlayType::Empty
        );
    }

    #[test]
    fn mp4_without_codecs_is_maybe() {
        assert_eq!(can_play_type("video/mp4"), CanPlayType::Maybe);
        assert_eq!(can_play_type("audio/mp4"), CanPlayType::Maybe);
        assert_eq!(can_play_type("application/mp4"), CanPlayType::Maybe);
    }

    #[test]
    fn mp4_with_supported_codecs_is_probably() {
        assert_eq!(
            can_play_type("video/mp4; codecs=\"avc1.42E01E, mp4a.40.2\""),
            CanPlayType::Probably
        );
        assert_eq!(
            can_play_type("video/mp4; codecs=\"hev1.1.6.L93.B0\""),
            CanPlayType::Probably
        );
        assert_eq!(
            can_play_type("video/mp4; codecs=\"av01.0.04M.08\""),
            CanPlayType::Probably
        );
        assert_eq!(
            can_play_type("audio/mp4; codecs=\"mp4a.40.2\""),
            CanPlayType::Probably
        );
    }

    #[test]
    fn mp4_with_unsupported_codec_is_empty() {
        assert_eq!(
            can_play_type("video/mp4; codecs=\"theora\""),
            CanPlayType::Empty
        );
        assert_eq!(
            can_play_type("video/mp4; codecs=\"avc1.42E01E, theora\""),
            CanPlayType::Empty
        );
    }

    #[test]
    fn webm_family() {
        assert_eq!(can_play_type("video/webm"), CanPlayType::Maybe);
        assert_eq!(
            can_play_type("video/webm; codecs=\"vp9\""),
            CanPlayType::Probably
        );
        assert_eq!(
            can_play_type("video/webm; codecs=\"vp09.00.10.08, opus\""),
            CanPlayType::Probably
        );
        assert_eq!(
            can_play_type("audio/webm; codecs=\"opus\""),
            CanPlayType::Probably
        );
        assert_eq!(
            can_play_type("video/webm; codecs=\"avc1.42E01E\""),
            CanPlayType::Empty
        );
    }

    #[test]
    fn unknown_family_is_empty() {
        assert_eq!(can_play_type("video/quicktime"), CanPlayType::Empty);
        assert_eq!(can_play_type("video/x-matroska"), CanPlayType::Empty);
        assert_eq!(can_play_type("audio/mpeg"), CanPlayType::Empty);
        assert_eq!(can_play_type(""), CanPlayType::Empty);
        assert_eq!(can_play_type("   "), CanPlayType::Empty);
    }

    #[test]
    fn codec_matching_is_case_insensitive_and_prefix_based() {
        assert_eq!(
            can_play_type("video/mp4; codecs=\"AVC1.42E01E\""),
            CanPlayType::Probably
        );
        assert_eq!(
            can_play_type("video/mp4; codecs=\"MP4A.40.2\""),
            CanPlayType::Probably
        );
    }

    #[test]
    fn empty_codecs_param_is_maybe() {
        assert_eq!(can_play_type("video/mp4; codecs=\"\""), CanPlayType::Maybe);
        assert_eq!(can_play_type("video/mp4; codecs="), CanPlayType::Maybe);
    }

    #[test]
    fn quoted_codecs_with_spaces_and_commas() {
        assert_eq!(
            can_play_type("video/mp4; codecs=\"avc1.42E01E, mp4a.40.2\""),
            CanPlayType::Probably
        );
        // Unquoted multi-codec lists are tolerated too.
        assert_eq!(
            can_play_type("video/mp4; codecs=avc1.42E01E, mp4a.40.2"),
            CanPlayType::Probably
        );
    }

    #[test]
    fn as_str_matches_spec_strings() {
        assert_eq!(CanPlayType::Probably.as_str(), "probably");
        assert_eq!(CanPlayType::Maybe.as_str(), "maybe");
        assert_eq!(CanPlayType::Empty.as_str(), "");
        assert_eq!(CanPlayType::Probably.to_string(), "probably");
        assert!(CanPlayType::Probably.is_supported());
        assert!(CanPlayType::Maybe.is_supported());
        assert!(!CanPlayType::Empty.is_supported());
    }
}
