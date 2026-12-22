//! In-tree WAV (RIFF/WAVE) decoder — no new dependency.
//!
//! Hand-rolled rather than pulled from a crate for the same reason the GIF
//! and BMP decoders in [`crate::image`] are in-tree: the container is a
//! 44-byte header plus little-endian samples, a codec crate would cost more
//! in dependency/licence surface than the ~300 lines it replaces, and the
//! spec's "custom parsers, no httparse-class deps" policy prefers it.
//!
//! ## Supported
//!
//! | tag | bits | notes |
//! |-----|------|-------|
//! | `1` (PCM) | 8 / 16 / 24 / 32 | 8-bit is *unsigned*, the rest signed LE |
//! | `3` (IEEE float) | 32 / 64 | straight `f32`/`f64` LE |
//! | `0xFFFE` (extensible) | as above | sub-format GUID resolves to PCM or float |
//!
//! Mono, stereo and multichannel (up to [`MAX_AUDIO_CHANNELS`]) with any
//! sample rate; extra chunks (`LIST`, `fact`, `bext`, `id3 `, …) are
//! skipped, and a `data` chunk declared as `0xFFFFFFFF` (the streaming
//! convention) is clamped to the bytes actually present.
//!
//! ## Not supported
//!
//! `WAVE_FORMAT_EXTENSIBLE` with `ValidBitsPerSample < ContainerBits` is
//! decoded at container depth (the low bits are zero-extended, which is
//! what every player does), and A-law/µ-law (`6`/`7`) plus sub-8-bit depths
//! are rejected with [`AudioDecodeError::UnsupportedFormat`].

use super::buffer::{AudioBuffer, AudioBufferError};
use super::decode::AudioDecodeError;
use super::{MAX_AUDIO_BYTES, MAX_AUDIO_CHANNELS};

/// Why Ogg / MP3 / WebM are not decoded here, and what would change that.
///
/// Kept as a `const` (rather than only a doc comment) so the prelude host
/// fn and the error messages can quote the same text.
pub const CODEC_NOTE: &str = "OGG/MP3/WebM need a real codec (Vorbis/Opus/MP3); \
     no such crate is in the workspace Cargo.lock, and adding one \
     (lewton/symphonia/minimp3) would pull a large dependency tree, so the \
     container is rejected with a typed error instead of decoded.";

/// `WAVE_FORMAT_PCM` — integer samples.
const WAVE_FORMAT_PCM: u16 = 1;
/// `WAVE_FORMAT_IEEE_FLOAT` — `f32`/`f64` samples.
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// `WAVE_FORMAT_EXTENSIBLE` — real format tag lives in the sub-format GUID.
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// Decode a RIFF/WAVE file into an [`AudioBuffer`].
///
/// ```text
///  "RIFF" <size> "WAVE"
///    ├─ "fmt " <16|40>  audio_format, channels, sample_rate, bits [, extensible]
///    └─ "data" <size>   interleaved frames, little-endian
/// ```
pub fn decode_wav(data: &[u8]) -> Result<AudioBuffer, AudioDecodeError> {
    if data.len() > MAX_AUDIO_BYTES {
        return Err(AudioDecodeError::TooLarge {
            detail: format!(
                "{} bytes exceeds the {MAX_AUDIO_BYTES}-byte WAV limit",
                data.len()
            ),
        });
    }
    if data.len() < 12 {
        return Err(AudioDecodeError::Truncated {
            detail: format!("WAV needs at least 12 header bytes, got {}", data.len()),
        });
    }
    if &data[0..4] != b"RIFF" {
        return Err(AudioDecodeError::Invalid {
            detail: "missing RIFF signature".into(),
        });
    }
    if &data[8..12] != b"WAVE" {
        return Err(AudioDecodeError::Invalid {
            detail: "RIFF form is not WAVE".into(),
        });
    }

    // Walk the chunk list. `fmt ` must precede `data` in a well-formed file,
    // but we scan everything first so a `LIST`/`fact` chunk in front of
    // `fmt ` cannot break us.
    let mut fmt: Option<FmtChunk> = None;
    let mut data_chunk: Option<(usize, usize)> = None;
    let mut off = 12usize;
    while off + 8 <= data.len() {
        let id = &data[off..off + 4];
        let declared =
            u32::from_le_bytes([data[off + 4], data[off + 5], data[off + 6], data[off + 7]])
                as usize;
        let body = off + 8;
        let available = data.len() - body;

        if id == b"fmt " && fmt.is_none() {
            fmt = Some(parse_fmt(
                &data[body..data.len().min(body + declared.max(16))],
                declared,
            )?);
        } else if id == b"data" && data_chunk.is_none() {
            // Streaming writers declare 0xFFFFFFFF and just append samples.
            let len = if declared > available {
                if declared == u32::MAX as usize {
                    available
                } else {
                    return Err(AudioDecodeError::Truncated {
                        detail: format!(
                            "data chunk declares {declared} bytes but only {available} remain"
                        ),
                    });
                }
            } else {
                declared
            };
            data_chunk = Some((body, len));
        }

        if declared > available {
            // Truncated trailing chunk: nothing after it is reachable.
            break;
        }
        // Chunks are word-aligned: an odd size is followed by one pad byte.
        off = body + declared + (declared & 1);
    }

    let fmt = fmt.ok_or(AudioDecodeError::Invalid {
        detail: "missing fmt chunk".into(),
    })?;
    let (data_off, data_len) = data_chunk.ok_or(AudioDecodeError::Invalid {
        detail: "missing data chunk".into(),
    })?;

    decode_frames(data, data_off, data_len, &fmt)
}

/// Parsed `fmt ` chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FmtChunk {
    /// Resolved format tag (extensible is resolved to PCM or float).
    format_tag: u16,
    channels: u16,
    sample_rate: u32,
    /// Container bits per sample (8/16/24/32/64).
    bits: u16,
    /// Bytes per frame, including any inter-channel padding.
    block_align: u16,
}

/// Sample storage width, resolved from tag + bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleFormat {
    U8,
    I16,
    I24,
    I32,
    F32,
    F64,
}

impl SampleFormat {
    fn bytes_per_sample(self) -> usize {
        match self {
            SampleFormat::U8 => 1,
            SampleFormat::I16 => 2,
            SampleFormat::I24 => 3,
            SampleFormat::I32 | SampleFormat::F32 => 4,
            SampleFormat::F64 => 8,
        }
    }
}

/// Parse the `fmt ` chunk body. `declared` is the chunk's declared size
/// (a short body is an error, a long one is fine — trailing bytes ignored).
fn parse_fmt(body: &[u8], declared: usize) -> Result<FmtChunk, AudioDecodeError> {
    if body.len() < 16 || declared < 16 {
        return Err(AudioDecodeError::Truncated {
            detail: format!("fmt chunk needs 16 bytes, got {}", body.len().min(declared)),
        });
    }
    let format_tag = u16::from_le_bytes([body[0], body[1]]);
    let channels = u16::from_le_bytes([body[2], body[3]]);
    let sample_rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
    let block_align = u16::from_le_bytes([body[12], body[13]]);
    let bits = u16::from_le_bytes([body[14], body[15]]);

    // WAVE_FORMAT_EXTENSIBLE: cbSize(2) ValidBits(2) ChannelMask(4) GUID(16).
    let mut tag = format_tag;
    if format_tag == WAVE_FORMAT_EXTENSIBLE {
        if body.len() < 40 || declared < 40 {
            return Err(AudioDecodeError::Invalid {
                detail: "WAVE_FORMAT_EXTENSIBLE fmt chunk needs 40 bytes".into(),
            });
        }
        let cb_size = u16::from_le_bytes([body[16], body[17]]);
        if cb_size < 22 {
            return Err(AudioDecodeError::Invalid {
                detail: format!("extensible cbSize {cb_size} < 22"),
            });
        }
        // Sub-format GUID: first two bytes are the real format tag.
        tag = u16::from_le_bytes([body[24], body[25]]);
    }

    if channels == 0 || channels as usize > MAX_AUDIO_CHANNELS {
        return Err(AudioDecodeError::UnsupportedFormat {
            detail: format!("{channels} channels"),
        });
    }
    if sample_rate == 0 {
        return Err(AudioDecodeError::Invalid {
            detail: "sample rate is 0".into(),
        });
    }

    Ok(FmtChunk {
        format_tag: tag,
        channels,
        sample_rate,
        bits,
        block_align,
    })
}

/// Resolve tag + bits to a concrete sample layout.
fn sample_format(fmt: &FmtChunk) -> Result<SampleFormat, AudioDecodeError> {
    let unsupported = |what: &str| AudioDecodeError::UnsupportedFormat {
        detail: format!("{} (tag {}, {} bits)", what, fmt.format_tag, fmt.bits),
    };
    match fmt.format_tag {
        WAVE_FORMAT_PCM => match fmt.bits {
            8 => Ok(SampleFormat::U8),
            16 => Ok(SampleFormat::I16),
            24 => Ok(SampleFormat::I24),
            32 => Ok(SampleFormat::I32),
            _ => Err(unsupported("PCM bit depth")),
        },
        WAVE_FORMAT_IEEE_FLOAT => match fmt.bits {
            32 => Ok(SampleFormat::F32),
            64 => Ok(SampleFormat::F64),
            _ => Err(unsupported("float bit depth")),
        },
        other => Err(unsupported(&format!("format tag {other}"))),
    }
}

/// Turn the interleaved `data` chunk into planar `f32` channels.
fn decode_frames(
    file: &[u8],
    data_off: usize,
    data_len: usize,
    fmt: &FmtChunk,
) -> Result<AudioBuffer, AudioDecodeError> {
    let sf = sample_format(fmt)?;
    let bps = sf.bytes_per_sample();
    let channels = fmt.channels as usize;
    let min_frame = channels * bps;
    let frame = if fmt.block_align == 0 {
        min_frame
    } else if (fmt.block_align as usize) < min_frame {
        return Err(AudioDecodeError::Invalid {
            detail: format!(
                "block align {} < {} bytes needed for {} channel(s) at {} bits",
                fmt.block_align, min_frame, channels, fmt.bits
            ),
        });
    } else {
        fmt.block_align as usize
    };

    if frame == 0 {
        return Err(AudioDecodeError::Invalid {
            detail: "zero-sized audio frame".into(),
        });
    }

    let frames = data_len / frame;
    // Bound the allocation *before* touching the samples: a hostile file can
    // declare a huge `data` chunk, and `frames * channels` f32s must not be
    // allowed to exhaust the host.
    let total_samples = frames.saturating_mul(channels);
    if frames > super::MAX_AUDIO_FRAMES || total_samples > super::MAX_AUDIO_FRAMES {
        return Err(AudioDecodeError::TooLarge {
            detail: format!("{frames} frames x {channels} channels exceeds the sample budget"),
        });
    }
    let samples = &file[data_off..data_off + frames * frame];
    let mut out: Vec<Vec<f32>> = Vec::with_capacity(channels);
    for _ in 0..channels {
        out.push(Vec::with_capacity(frames));
    }
    for frame_bytes in samples.chunks_exact(frame) {
        for (c, chan) in out.iter_mut().enumerate() {
            let at = c * bps;
            chan.push(read_sample(&frame_bytes[at..at + bps], sf));
        }
    }

    AudioBuffer::from_planar(fmt.sample_rate as f64, out).map_err(buffer_error)
}

/// Map the buffer-model errors that can only mean "the file lied to us".
fn buffer_error(e: AudioBufferError) -> AudioDecodeError {
    match e {
        AudioBufferError::InvalidChannelCount(n) => AudioDecodeError::UnsupportedFormat {
            detail: format!("{n} channels"),
        },
        AudioBufferError::InvalidSampleRate(r) => AudioDecodeError::Invalid {
            detail: format!("sample rate {r}"),
        },
        AudioBufferError::LengthTooLarge(n) => AudioDecodeError::TooLarge {
            detail: format!("{n} frames"),
        },
        other => AudioDecodeError::Invalid {
            detail: other.to_string(),
        },
    }
}

/// Read one sample and normalise to `[-1.0, 1.0]`.
fn read_sample(b: &[u8], sf: SampleFormat) -> f32 {
    match sf {
        // 8-bit WAV is unsigned with a 128 centre.
        SampleFormat::U8 => (b[0] as f32 - 128.0) / 128.0,
        SampleFormat::I16 => i16::from_le_bytes([b[0], b[1]]) as f32 / 32_768.0,
        SampleFormat::I24 => {
            let raw = (b[0] as i32) | ((b[1] as i32) << 8) | ((b[2] as i32) << 16);
            // Sign-extend the 24-bit value into an i32.
            let signed = if raw & 0x0080_0000 != 0 {
                raw | !0x00FF_FFFF
            } else {
                raw
            };
            signed as f32 / 8_388_608.0
        }
        SampleFormat::I32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0,
        SampleFormat::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        SampleFormat::F64 => {
            f64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as f32
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a RIFF/WAVE file from planar channel data.
    fn build_wav(tag: u16, bits: u16, channels: u16, rate: u32, planar: &[Vec<i64>]) -> Vec<u8> {
        let bps = (bits / 8) as usize;
        let frames = planar[0].len();
        let block_align = (channels as usize) * bps;
        let data_len = frames * block_align;

        let mut fmt_body = Vec::new();
        fmt_body.extend_from_slice(&tag.to_le_bytes());
        fmt_body.extend_from_slice(&channels.to_le_bytes());
        fmt_body.extend_from_slice(&rate.to_le_bytes());
        fmt_body.extend_from_slice(&((rate as usize * block_align) as u32).to_le_bytes());
        fmt_body.extend_from_slice(&(block_align as u16).to_le_bytes());
        fmt_body.extend_from_slice(&bits.to_le_bytes());

        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        let riff_size = 4 + (8 + fmt_body.len()) + (8 + data_len);
        out.extend_from_slice(&(riff_size as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&(fmt_body.len() as u32).to_le_bytes());
        out.extend_from_slice(&fmt_body);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data_len as u32).to_le_bytes());
        for i in 0..frames {
            for chan in planar.iter() {
                let v = chan[i];
                match bits {
                    8 => out.push((v + 128) as u8),
                    16 => out.extend_from_slice(&(v as i16).to_le_bytes()),
                    24 => {
                        let v = v as i32;
                        out.push((v & 0xFF) as u8);
                        out.push(((v >> 8) & 0xFF) as u8);
                        out.push(((v >> 16) & 0xFF) as u8);
                    }
                    32 => out.extend_from_slice(&(v as i32).to_le_bytes()),
                    _ => unreachable!(),
                }
            }
        }
        out
    }

    /// Same, but for float sample data (tag 3).
    fn build_wav_float(bits: u16, channels: u16, rate: u32, planar: &[Vec<f64>]) -> Vec<u8> {
        let bps = (bits / 8) as usize;
        let frames = planar[0].len();
        let block_align = (channels as usize) * bps;
        let data_len = frames * block_align;

        let mut fmt_body = Vec::new();
        fmt_body.extend_from_slice(&3u16.to_le_bytes());
        fmt_body.extend_from_slice(&channels.to_le_bytes());
        fmt_body.extend_from_slice(&rate.to_le_bytes());
        fmt_body.extend_from_slice(&((rate as usize * block_align) as u32).to_le_bytes());
        fmt_body.extend_from_slice(&(block_align as u16).to_le_bytes());
        fmt_body.extend_from_slice(&bits.to_le_bytes());

        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        let riff_size = 4 + (8 + fmt_body.len()) + (8 + data_len);
        out.extend_from_slice(&(riff_size as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&(fmt_body.len() as u32).to_le_bytes());
        out.extend_from_slice(&fmt_body);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data_len as u32).to_le_bytes());
        for i in 0..frames {
            for chan in planar.iter() {
                match bits {
                    32 => out.extend_from_slice(&(chan[i] as f32).to_le_bytes()),
                    64 => out.extend_from_slice(&chan[i].to_le_bytes()),
                    _ => unreachable!(),
                }
            }
        }
        out
    }

    /// Build a WAV around a raw `data` payload (for bit depths the planar
    /// builders do not model, e.g. 12-bit).
    fn build_wav_raw(tag: u16, bits: u16, channels: u16, rate: u32, payload: &[u8]) -> Vec<u8> {
        let block_align = (channels as usize) * (bits as usize / 8).max(1);
        let mut fmt_body = Vec::new();
        fmt_body.extend_from_slice(&tag.to_le_bytes());
        fmt_body.extend_from_slice(&channels.to_le_bytes());
        fmt_body.extend_from_slice(&rate.to_le_bytes());
        fmt_body.extend_from_slice(&((rate as usize * block_align) as u32).to_le_bytes());
        fmt_body.extend_from_slice(&(block_align as u16).to_le_bytes());
        fmt_body.extend_from_slice(&bits.to_le_bytes());
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        let riff_size = 4 + (8 + 16) + (8 + payload.len());
        out.extend_from_slice(&(riff_size as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&fmt_body);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn wav_16bit_stereo_exact_samples() {
        let wav = build_wav(
            1,
            16,
            2,
            44_100,
            &[
                vec![0, 32_767, -32_768, 16_384],
                vec![-1, 1, -16_384, 12_345],
            ],
        );
        let buf = decode_wav(&wav).expect("decode");
        assert_eq!(buf.number_of_channels(), 2);
        assert_eq!(buf.length(), 4);
        assert_eq!(buf.sample_rate(), 44_100.0);
        let l = buf.get_channel_data(0).unwrap();
        let r = buf.get_channel_data(1).unwrap();
        assert_eq!(l[0], 0.0);
        assert!((l[1] - 32_767.0 / 32_768.0).abs() < 1e-12);
        assert_eq!(l[2], -1.0);
        assert!((l[3] - 0.5).abs() < 1e-12);
        // -1 LSB is the smallest non-zero negative value, not -1.0.
        assert!((r[0] - (-1.0 / 32_768.0)).abs() < 1e-12);
        assert!((r[1] - (1.0 / 32_768.0)).abs() < 1e-12);
        assert_eq!(r[2], -0.5);
        assert!((r[3] - 12_345.0 / 32_768.0).abs() < 1e-12);
    }

    #[test]
    fn wav_8bit_mono_is_unsigned_centred() {
        // Byte values 128/255/0/192/64 → 0.0 / +127/128 / -1.0 / +0.5 / -0.5.
        let wav = build_wav(1, 8, 1, 8_000, &[vec![0, 127, -128, 64, -64]]);
        let buf = decode_wav(&wav).expect("decode");
        let d = buf.get_channel_data(0).unwrap();
        assert_eq!(d[0], 0.0);
        assert!((d[1] - 127.0 / 128.0).abs() < 1e-6);
        assert_eq!(d[2], -1.0);
        assert!((d[3] - 0.5).abs() < 1e-6);
        assert_eq!(d[4], -0.5);
    }

    #[test]
    fn wav_24bit_stereo_sign_extends() {
        let wav = build_wav(
            1,
            24,
            2,
            48_000,
            &[
                vec![0, 8_388_607, -8_388_608, -1],
                vec![4_194_304, -4_194_304, 1, -8_388_607],
            ],
        );
        let buf = decode_wav(&wav).expect("decode");
        assert_eq!(buf.sample_rate(), 48_000.0);
        let l = buf.get_channel_data(0).unwrap();
        let r = buf.get_channel_data(1).unwrap();
        assert_eq!(l[0], 0.0);
        assert!((l[1] - (8_388_607.0 / 8_388_608.0)).abs() < 1e-7);
        assert_eq!(l[2], -1.0);
        assert!((l[3] - (-1.0 / 8_388_608.0)).abs() < 1e-7);
        assert!((r[0] - 0.5).abs() < 1e-7);
        assert_eq!(r[1], -0.5);
        assert!((r[2] - (1.0 / 8_388_608.0)).abs() < 1e-7);
        assert!((r[3] + (8_388_607.0 / 8_388_608.0)).abs() < 1e-7);
    }

    #[test]
    fn wav_32bit_int_mono() {
        let wav = build_wav(
            1,
            32,
            1,
            44_100,
            &[vec![0, 2_147_483_647, -2_147_483_648, 1_073_741_824]],
        );
        let buf = decode_wav(&wav).expect("decode");
        let d = buf.get_channel_data(0).unwrap();
        assert_eq!(d[0], 0.0);
        assert!((d[1] - (2_147_483_647.0 / 2_147_483_648.0)).abs() < 1e-9);
        assert_eq!(d[2], -1.0);
        assert!((d[3] - 0.5).abs() < 1e-9);
    }

    #[test]
    fn wav_32bit_float_round_trips_exactly() {
        let src = vec![0.0f64, 0.5, -0.5, 1.0, -1.0, 0.25, -0.125];
        let wav = build_wav_float(32, 1, 44_100, std::slice::from_ref(&src));
        let buf = decode_wav(&wav).expect("decode");
        let d = buf.get_channel_data(0).unwrap();
        for (i, v) in src.iter().enumerate() {
            assert_eq!(d[i], *v as f32, "sample {i}");
        }
    }

    #[test]
    fn wav_64bit_float_stereo() {
        let wav = build_wav_float(
            64,
            2,
            96_000,
            &[vec![0.0, 0.75, -0.75], vec![-1.0, 1.0, 0.125]],
        );
        let buf = decode_wav(&wav).expect("decode");
        assert_eq!(buf.sample_rate(), 96_000.0);
        assert_eq!(buf.number_of_channels(), 2);
        let l = buf.get_channel_data(0).unwrap();
        let r = buf.get_channel_data(1).unwrap();
        assert_eq!(l[1], 0.75);
        assert_eq!(l[2], -0.75);
        assert_eq!(r[0], -1.0);
        assert_eq!(r[2], 0.125);
    }

    #[test]
    fn wav_multichannel_keeps_channels_separate() {
        // 6-channel (5.1) 16-bit: each channel carries its own index value.
        let planar: Vec<Vec<i64>> = (0..6)
            .map(|c| vec![c * 1000, c * 1000 + 1, c * 1000 + 2])
            .collect();
        let wav = build_wav(1, 16, 6, 44_100, &planar);
        let buf = decode_wav(&wav).expect("decode");
        assert_eq!(buf.number_of_channels(), 6);
        assert_eq!(buf.length(), 3);
        for c in 0..6 {
            let d = buf.get_channel_data(c).unwrap();
            for (i, v) in d.iter().enumerate() {
                let expected = (c * 1000 + i) as f32 / 32_768.0;
                assert!((v - expected).abs() < 1e-6, "ch {c} sample {i}: {v}");
            }
        }
    }

    #[test]
    fn wav_extensible_pcm_and_float() {
        // Hand-build an extensible file: fmt body is 40 bytes with the real
        // tag in the sub-format GUID.
        let build_ext = |tag: u16, bits: u16, planar: &[Vec<i64>]| -> Vec<u8> {
            let bps = (bits / 8) as usize;
            let channels = planar.len() as u16;
            let frames = planar[0].len();
            let block_align = channels as usize * bps;
            let mut fmt_body = Vec::new();
            fmt_body.extend_from_slice(&0xFFFEu16.to_le_bytes());
            fmt_body.extend_from_slice(&channels.to_le_bytes());
            fmt_body.extend_from_slice(&44_100u32.to_le_bytes());
            fmt_body.extend_from_slice(&((44_100usize * block_align) as u32).to_le_bytes());
            fmt_body.extend_from_slice(&(block_align as u16).to_le_bytes());
            fmt_body.extend_from_slice(&bits.to_le_bytes());
            fmt_body.extend_from_slice(&22u16.to_le_bytes()); // cbSize
            fmt_body.extend_from_slice(&bits.to_le_bytes()); // valid bits
            fmt_body.extend_from_slice(&0x3u32.to_le_bytes()); // channel mask
            fmt_body.extend_from_slice(&tag.to_le_bytes()); // sub-format GUID (tag first)
            fmt_body.extend_from_slice(&[0; 14]);
            assert_eq!(fmt_body.len(), 40);

            let mut out = Vec::new();
            out.extend_from_slice(b"RIFF");
            let riff_size = 4 + (8 + 40) + (8 + frames * block_align);
            out.extend_from_slice(&(riff_size as u32).to_le_bytes());
            out.extend_from_slice(b"WAVE");
            out.extend_from_slice(b"fmt ");
            out.extend_from_slice(&40u32.to_le_bytes());
            out.extend_from_slice(&fmt_body);
            out.extend_from_slice(b"data");
            out.extend_from_slice(&((frames * block_align) as u32).to_le_bytes());
            for i in 0..frames {
                for chan in planar.iter() {
                    let v = chan[i];
                    match bits {
                        16 => out.extend_from_slice(&(v as i16).to_le_bytes()),
                        _ => out.extend_from_slice(&(v as i32).to_le_bytes()),
                    }
                }
            }
            out
        };

        let pcm = build_ext(1, 16, &[vec![16_384, -16_384]]);
        let buf = decode_wav(&pcm).expect("extensible pcm");
        let d = buf.get_channel_data(0).unwrap();
        assert!((d[0] - 0.5).abs() < 1e-9);
        assert_eq!(d[1], -0.5);

        let float = build_ext(3, 32, &[vec![0x3F000000, 0xBF000000]]);
        let buf = decode_wav(&float).expect("extensible float");
        let d = buf.get_channel_data(0).unwrap();
        assert!((d[0] - 0.5).abs() < 1e-9);
        assert_eq!(d[1], -0.5);
    }

    #[test]
    fn wav_skips_leading_chunks() {
        // LIST + fact before fmt/data must not confuse the chunk walker.
        let mut wav = build_wav(1, 16, 1, 22_050, &[vec![1_000, -1_000]]);
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        let riff_size = 4 + (8 + 12) + (8 + 4) + (wav.len() - 12);
        out.extend_from_slice(&(riff_size as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"LIST");
        out.extend_from_slice(&12u32.to_le_bytes());
        out.extend_from_slice(b"INFOhello!!!");
        out.extend_from_slice(b"fact");
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&wav[12..]);
        wav = out;
        let buf = decode_wav(&wav).expect("decode with extra chunks");
        assert_eq!(buf.length(), 2);
        assert_eq!(buf.sample_rate(), 22_050.0);
        assert!((buf.get_channel_data(0).unwrap()[0] - 1_000.0 / 32_768.0).abs() < 1e-6);
    }

    #[test]
    fn wav_sine_wave_round_trip_within_one_lsb() {
        // 1 kHz sine at 44.1 kHz, 16-bit: quantise, decode, compare.
        let rate = 44_100.0f64;
        let freq = 1_000.0f64;
        let frames = 512usize;
        let mut left = Vec::with_capacity(frames);
        let mut right = Vec::with_capacity(frames);
        for i in 0..frames {
            let t = i as f64 / rate;
            let l = (2.0 * std::f64::consts::PI * freq * t).sin();
            let r = (2.0 * std::f64::consts::PI * freq * t + 0.5).cos();
            // Quantise to the full 16-bit range, clamped to i16.
            let q = |v: f64| (v * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i64;
            left.push(q(l));
            right.push(q(r));
        }
        let wav = build_wav(1, 16, 2, rate as u32, &[left, right]);
        let buf = decode_wav(&wav).expect("decode");
        assert_eq!(buf.length(), frames);
        let l = buf.get_channel_data(0).unwrap();
        let r = buf.get_channel_data(1).unwrap();
        for i in 0..frames {
            let t = i as f64 / rate;
            let want_l = (2.0 * std::f64::consts::PI * freq * t).sin();
            let want_r = (2.0 * std::f64::consts::PI * freq * t + 0.5).cos();
            // Within one 16-bit LSB of the ideal signal.
            assert!((l[i] as f64 - want_l).abs() <= 1.0 / 32_768.0, "L@{i}");
            assert!((r[i] as f64 - want_r).abs() <= 1.0 / 32_768.0, "R@{i}");
        }
    }

    #[test]
    fn wav_odd_chunk_size_is_word_aligned() {
        // A `LIST` chunk with an odd size is followed by one pad byte; the
        // walker must skip it or `data` is never found.
        let wav = build_wav(1, 16, 1, 8_000, &[vec![100]]);
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        let riff_size = 4 + (8 + 5 + 1) + (wav.len() - 12);
        out.extend_from_slice(&(riff_size as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"LIST");
        out.extend_from_slice(&5u32.to_le_bytes());
        out.extend_from_slice(b"INFOx");
        out.push(0); // pad byte
        out.extend_from_slice(&wav[12..]);
        let buf = decode_wav(&out).expect("decode past odd chunk");
        assert_eq!(buf.length(), 1);
    }

    #[test]
    fn wav_streaming_data_size_is_clamped() {
        let mut wav = build_wav(1, 16, 1, 8_000, &[vec![7, -7]]);
        // Rewrite the data chunk size to the streaming sentinel.
        let data_size_off = wav.len() - 8;
        wav[data_size_off..data_size_off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        let buf = decode_wav(&wav).expect("clamped decode");
        assert_eq!(buf.length(), 2);
        assert!((buf.get_channel_data(0).unwrap()[0] - 7.0 / 32_768.0).abs() < 1e-6);
    }

    #[test]
    fn wav_block_align_padding_is_respected() {
        // block_align larger than channels*bits/8 (padded frames).
        let frames = 2usize;
        let mut fmt_body = Vec::new();
        fmt_body.extend_from_slice(&1u16.to_le_bytes());
        fmt_body.extend_from_slice(&1u16.to_le_bytes());
        fmt_body.extend_from_slice(&8_000u32.to_le_bytes());
        fmt_body.extend_from_slice(&(8_000u32 * 6).to_le_bytes());
        fmt_body.extend_from_slice(&6u16.to_le_bytes()); // 2 bytes sample + 4 pad
        fmt_body.extend_from_slice(&16u16.to_le_bytes());
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        let riff_size = 4 + (8 + 16) + (8 + frames * 6);
        out.extend_from_slice(&(riff_size as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&fmt_body);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&((frames * 6) as u32).to_le_bytes());
        for v in [16_384i32, -16_384] {
            out.extend_from_slice(&(v as i16).to_le_bytes()); // 2-byte sample
            out.extend_from_slice(&[0xAA; 4]); // 4 bytes padding
        }
        let buf = decode_wav(&out).expect("padded frames");
        assert_eq!(buf.length(), 2);
        assert!((buf.get_channel_data(0).unwrap()[0] - 0.5).abs() < 1e-9);
        assert_eq!(buf.get_channel_data(0).unwrap()[1], -0.5);
    }

    // ---- corrupt / hostile inputs -------------------------------------

    #[test]
    fn wav_rejects_non_riff() {
        let e = decode_wav(b"OggS\x00\x02\x00\x00not a wave file at all....").unwrap_err();
        assert!(matches!(e, AudioDecodeError::Invalid { .. }), "{e:?}");
    }

    #[test]
    fn wav_rejects_riff_but_not_wave() {
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&36u32.to_le_bytes());
        v.extend_from_slice(b"AVI ");
        v.extend_from_slice(&[0u8; 24]);
        let e = decode_wav(&v).unwrap_err();
        assert!(matches!(e, AudioDecodeError::Invalid { .. }), "{e:?}");
    }

    #[test]
    fn wav_rejects_short_header() {
        let e = decode_wav(b"RIFF\x24\x00\x00\x00WAV").unwrap_err();
        assert!(matches!(e, AudioDecodeError::Truncated { .. }), "{e:?}");
    }

    #[test]
    fn wav_rejects_missing_fmt() {
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&28u32.to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(b"data");
        v.extend_from_slice(&4u32.to_le_bytes());
        v.extend_from_slice(&[0u8; 4]);
        let e = decode_wav(&v).unwrap_err();
        assert!(matches!(e, AudioDecodeError::Invalid { .. }), "{e:?}");
    }

    #[test]
    fn wav_rejects_missing_data() {
        let wav = build_wav(1, 16, 1, 8_000, &[vec![1]]);
        // Cut everything from the `data` chunk id onwards.
        let cut = wav.len() - 8 - 2;
        let e = decode_wav(&wav[..cut]).unwrap_err();
        assert!(matches!(e, AudioDecodeError::Invalid { .. }), "{e:?}");
    }

    #[test]
    fn wav_rejects_truncated_data_chunk() {
        let mut wav = build_wav(1, 16, 1, 8_000, &[vec![1, 2, 3, 4]]);
        let data_size_off = wav.len() - 8;
        wav[data_size_off..data_size_off + 4].copy_from_slice(&64u32.to_le_bytes());
        wav.truncate(wav.len() - 4); // only 4 of the declared 64 bytes present
        let e = decode_wav(&wav).unwrap_err();
        assert!(matches!(e, AudioDecodeError::Truncated { .. }), "{e:?}");
    }

    #[test]
    fn wav_rejects_unsupported_bit_depth() {
        // 12-bit PCM: not a depth any player ships, so we refuse it.
        let e = decode_wav(&build_wav_raw(1, 12, 1, 8_000, &[0x34, 0x12, 0x00, 0x00])).unwrap_err();
        assert!(
            matches!(e, AudioDecodeError::UnsupportedFormat { .. }),
            "{e:?}"
        );
        // 20-bit float is equally bogus.
        let e = decode_wav(&build_wav_raw(3, 20, 1, 8_000, &[0; 8])).unwrap_err();
        assert!(
            matches!(e, AudioDecodeError::UnsupportedFormat { .. }),
            "{e:?}"
        );
    }

    #[test]
    fn wav_rejects_alaw_mulaw_tags() {
        for tag in [6u16, 7] {
            let e = decode_wav(&build_wav(tag, 16, 1, 8_000, &[vec![1]])).unwrap_err();
            assert!(
                matches!(e, AudioDecodeError::UnsupportedFormat { .. }),
                "tag {tag}: {e:?}"
            );
        }
    }

    #[test]
    fn wav_rejects_zero_channels() {
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&36u32.to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes()); // PCM
        v.extend_from_slice(&0u16.to_le_bytes()); // 0 channels
        v.extend_from_slice(&8_000u32.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&0u16.to_le_bytes());
        v.extend_from_slice(&16u16.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&4u32.to_le_bytes());
        v.extend_from_slice(&[0u8; 4]);
        let e = decode_wav(&v).unwrap_err();
        assert!(
            matches!(e, AudioDecodeError::UnsupportedFormat { .. }),
            "{e:?}"
        );
    }

    #[test]
    fn wav_rejects_block_align_smaller_than_channels() {
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&36u32.to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&2u16.to_le_bytes()); // 2 channels
        v.extend_from_slice(&8_000u32.to_le_bytes());
        v.extend_from_slice(&16_000u32.to_le_bytes());
        v.extend_from_slice(&2u16.to_le_bytes()); // but only 2 bytes/frame
        v.extend_from_slice(&16u16.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&4u32.to_le_bytes());
        v.extend_from_slice(&[0u8; 4]);
        let e = decode_wav(&v).unwrap_err();
        assert!(matches!(e, AudioDecodeError::Invalid { .. }), "{e:?}");
    }

    #[test]
    fn wav_rejects_zero_sample_rate() {
        let e = decode_wav(&build_wav(1, 16, 1, 0, &[vec![1]])).unwrap_err();
        assert!(matches!(e, AudioDecodeError::Invalid { .. }), "{e:?}");
    }

    #[test]
    fn wav_zero_length_data_chunk_yields_empty_buffer() {
        // A `data` chunk of size 0 is legal (an empty recording); it must
        // decode to a zero-frame buffer rather than panic or error.
        let wav = build_wav_raw(1, 16, 2, 44_100, &[]);
        let buf = decode_wav(&wav).expect("decode");
        assert_eq!(buf.length(), 0);
        assert_eq!(buf.number_of_channels(), 2);
        assert_eq!(buf.sample_rate(), 44_100.0);
        assert_eq!(buf.duration(), 0.0);
        assert!(buf.get_channel_data(0).unwrap().is_empty());
    }

    #[test]
    fn wav_rejects_payload_over_the_sample_budget() {
        // 8-bit mono, one byte per frame: a payload just over the frame
        // budget must be refused before the planar allocation happens.
        let payload = vec![0x80u8; crate::audio::MAX_AUDIO_FRAMES + 1];
        let wav = build_wav_raw(1, 8, 1, 8_000, &payload);
        let e = decode_wav(&wav).unwrap_err();
        assert!(matches!(e, AudioDecodeError::TooLarge { .. }), "{e:?}");
    }

    #[test]
    fn wav_empty_input_is_truncated() {
        let e = decode_wav(&[]).unwrap_err();
        assert!(matches!(e, AudioDecodeError::Truncated { .. }), "{e:?}");
    }
}
