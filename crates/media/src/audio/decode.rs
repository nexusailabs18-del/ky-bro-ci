//! Format dispatch for [`crate::audio::decode_audio_data`].
//!
//! This is the seam the prelude host fn will call:
//!
//! ```text
//!  JS: ctx.decodeAudioData(arrayBuffer)
//!         │  (host fn, later wave — crates/jsrt + crates/cdp)
//!         ▼
//!  media::audio::decode_audio_data(&bytes) -> Result<AudioBuffer, AudioDecodeError>
//!         │
//!         ├─ RIFF/WAVE ──▶ wav::decode_wav        (in-tree, real samples)
//!         ├─ "OggS"    ──▶ UnsupportedFormat      (needs Vorbis/Opus codec)
//!         ├─ ID3/MPEG  ──▶ UnsupportedFormat      (needs MP3 codec)
//!         └─ EBML      ──▶ UnsupportedFormat      (needs WebM/Opus codec)
//! ```
//!
//! Only WAV decodes today. The other three are *detected* and rejected with
//! a typed error rather than mis-parsed as WAV, so a caller can tell "we
//! cannot decode this codec" apart from "these bytes are corrupt".

use thiserror::Error;

use super::buffer::AudioBuffer;
use super::wav;

/// Errors produced by audio decoding.
///
/// The variants map onto the Web Audio `decodeAudioData` rejection reasons
/// closely enough for the host fn to pick a `DOMException` name:
/// [`UnsupportedFormat`](AudioDecodeError::UnsupportedFormat) →
/// `EncodingError`-ish "unsupported codec",
/// [`Truncated`](AudioDecodeError::Truncated) /
/// [`Invalid`](AudioDecodeError::Invalid) → corrupt-data
/// `EncodingError`, [`TooLarge`](AudioDecodeError::TooLarge) → quota.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum AudioDecodeError {
    #[error("unsupported audio format: {detail}")]
    UnsupportedFormat { detail: String },
    #[error("truncated audio data: {detail}")]
    Truncated { detail: String },
    #[error("invalid audio data: {detail}")]
    Invalid { detail: String },
    #[error("audio data too large: {detail}")]
    TooLarge { detail: String },
}

/// Container formats we recognise by signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFormat {
    /// RIFF/WAVE — decoded in-tree.
    Wav,
    /// Ogg container (Vorbis / Opus / FLAC) — codec not available.
    Ogg,
    /// MP3 (ID3 tag or raw MPEG frame sync) — codec not available.
    Mp3,
    /// WebM / Matroska (EBML) — codec not available.
    Webm,
    /// Anything else.
    Unknown,
}

impl std::fmt::Display for AudioFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

impl AudioFormat {
    /// Short lowercase label, for logs and error messages.
    pub fn label(self) -> &'static str {
        match self {
            AudioFormat::Wav => "wav",
            AudioFormat::Ogg => "ogg",
            AudioFormat::Mp3 => "mp3",
            AudioFormat::Webm => "webm",
            AudioFormat::Unknown => "unknown",
        }
    }

    /// Whether [`decode_audio_data`] can produce samples for this format.
    pub fn is_decodable(self) -> bool {
        matches!(self, AudioFormat::Wav)
    }
}

/// Sniff the container format from the leading bytes.
pub fn detect_format(bytes: &[u8]) -> AudioFormat {
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return AudioFormat::Wav;
    }
    if bytes.starts_with(b"OggS") {
        return AudioFormat::Ogg;
    }
    // EBML header magic (Matroska / WebM).
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return AudioFormat::Webm;
    }
    // ID3v2 tag, or a raw MPEG audio frame sync (11 bits set).
    if bytes.starts_with(b"ID3") {
        return AudioFormat::Mp3;
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0 {
        return AudioFormat::Mp3;
    }
    AudioFormat::Unknown
}

/// Decode encoded audio bytes into an [`AudioBuffer`] — the engine-side
/// `decodeAudioData`.
///
/// WAV is decoded for real; Ogg/MP3/WebM are detected and rejected with
/// [`AudioDecodeError::UnsupportedFormat`] (see [`wav::CODEC_NOTE`] for why
/// no codec crate is pulled in).
pub fn decode_audio_data(bytes: &[u8]) -> Result<AudioBuffer, AudioDecodeError> {
    decode_audio_data_with_format(bytes).map(|(buf, _)| buf)
}

/// Same as [`decode_audio_data`], but also reports which container was
/// detected (useful for logging and for the host fn's error message).
pub fn decode_audio_data_with_format(
    bytes: &[u8],
) -> Result<(AudioBuffer, AudioFormat), AudioDecodeError> {
    let format = detect_format(bytes);
    match format {
        AudioFormat::Wav => wav::decode_wav(bytes).map(|b| (b, AudioFormat::Wav)),
        AudioFormat::Ogg | AudioFormat::Mp3 | AudioFormat::Webm => {
            Err(AudioDecodeError::UnsupportedFormat {
                detail: format!("{} ({})", format.label(), wav::CODEC_NOTE),
            })
        }
        AudioFormat::Unknown => Err(AudioDecodeError::UnsupportedFormat {
            detail: "unrecognised audio container".into(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav_bytes() -> Vec<u8> {
        // 16-bit mono 8 kHz, three frames.
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        let data = [0i16, 16_384, -16_384];
        let data_len = data.len() * 2;
        let riff_size = 4 + (8 + 16) + (8 + data_len);
        v.extend_from_slice(&(riff_size as u32).to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&8_000u32.to_le_bytes());
        v.extend_from_slice(&16_000u32.to_le_bytes());
        v.extend_from_slice(&2u16.to_le_bytes());
        v.extend_from_slice(&16u16.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(data_len as u32).to_le_bytes());
        for s in data {
            v.extend_from_slice(&s.to_le_bytes());
        }
        v
    }

    #[test]
    fn detects_wav() {
        assert_eq!(detect_format(&wav_bytes()), AudioFormat::Wav);
        assert!(AudioFormat::Wav.is_decodable());
    }

    #[test]
    fn detects_ogg_mp3_webm() {
        assert_eq!(detect_format(b"OggS\x00\x02\x00\x00"), AudioFormat::Ogg);
        assert_eq!(detect_format(b"ID3\x04\x00\x00\x00\x00"), AudioFormat::Mp3);
        // 0xFF 0xFB = MPEG-1 Layer 3 frame sync.
        assert_eq!(detect_format(&[0xFF, 0xFB, 0x90, 0x00]), AudioFormat::Mp3);
        assert_eq!(
            detect_format(&[0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x00, 0x00, 0x00]),
            AudioFormat::Webm
        );
        assert_eq!(
            detect_format(b"\x00\x00\x00\x00not audio"),
            AudioFormat::Unknown
        );
        for f in [
            AudioFormat::Ogg,
            AudioFormat::Mp3,
            AudioFormat::Webm,
            AudioFormat::Unknown,
        ] {
            assert!(!f.is_decodable(), "{f}");
        }
    }

    #[test]
    fn decode_audio_data_decodes_wav() {
        let (buf, fmt) = decode_audio_data_with_format(&wav_bytes()).expect("decode");
        assert_eq!(fmt, AudioFormat::Wav);
        assert_eq!(buf.sample_rate(), 8_000.0);
        assert_eq!(buf.length(), 3);
        assert_eq!(buf.number_of_channels(), 1);
        let d = buf.get_channel_data(0).unwrap();
        assert_eq!(d[0], 0.0);
        assert_eq!(d[1], 0.5);
        assert_eq!(d[2], -0.5);
        // duration = length / sampleRate
        assert!((buf.duration() - 3.0 / 8_000.0).abs() < 1e-12);
    }

    #[test]
    fn decode_audio_data_rejects_codec_containers_with_typed_error() {
        for bytes in [
            &b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00"[..],
            &b"ID3\x04\x00\x00\x00\x00\x00\x00"[..],
            &[0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x00, 0x00, 0x00][..],
        ] {
            let e = decode_audio_data(bytes).unwrap_err();
            match e {
                AudioDecodeError::UnsupportedFormat { detail } => {
                    assert!(detail.contains("codec"), "detail: {detail}");
                }
                other => panic!("expected UnsupportedFormat, got {other:?}"),
            }
        }
    }

    #[test]
    fn decode_audio_data_rejects_garbage() {
        let e = decode_audio_data(b"this is definitely not audio").unwrap_err();
        assert!(
            matches!(e, AudioDecodeError::UnsupportedFormat { .. }),
            "{e:?}"
        );
    }

    #[test]
    fn decode_audio_data_rejects_empty() {
        let e = decode_audio_data(&[]).unwrap_err();
        assert!(
            matches!(e, AudioDecodeError::UnsupportedFormat { .. }),
            "{e:?}"
        );
    }

    #[test]
    fn error_display_is_informative() {
        let e = AudioDecodeError::UnsupportedFormat {
            detail: "ogg (needs Vorbis)".into(),
        };
        assert_eq!(
            e.to_string(),
            "unsupported audio format: ogg (needs Vorbis)"
        );
        let e = AudioDecodeError::Truncated {
            detail: "data chunk declares 64 bytes but only 4 remain".into(),
        };
        assert!(e.to_string().contains("64 bytes"), "{e}");
    }
}
