//! Audio decode + buffer plumbing (KYVELIX-W151A).
//!
//! Before this module the engine had **no** audio decode path at all: the
//! `AudioContext` / `AudioBuffer` / `decodeAudioData` surface in
//! `crates/cdp/src/prelude.js` was a stub, so `<audio>` elements and Web
//! Audio graphs could never see real samples. This module lands the
//! engine-side half of that gap:
//!
//! ```text
//!  encoded bytes ──▶ decode_audio_data() ──▶ AudioBuffer (planar f32)
//!                                                │
//!                                                ├─▶ getChannelData / copyFromChannel / copyToChannel
//!                                                └─▶ resample_buffer (playback-rate) / mix_down_to_mono
//! ```
//!
//! ## Format support
//!
//! | format | decode | backend |
//! |--------|--------|---------|
//! | WAV (RIFF/WAVE, PCM + IEEE float, incl. `WAVE_FORMAT_EXTENSIBLE`) | yes | in-tree parser ([`wav`]) |
//! | Ogg (Vorbis/Opus/FLAC) | no | needs a codec crate — see [`wav::CODEC_NOTE`] |
//! | MP3 | no | needs a codec crate — see [`wav::CODEC_NOTE`] |
//! | WebM (Opus/Vorbis) | no | needs a codec crate — see [`wav::CODEC_NOTE`] |
//!
//! Everything is pure Rust with **no new dependency**: the WAV parser is
//! in-tree (same policy as the in-tree GIF/BMP decoders in
//! [`crate::image`]), and the container formats that need an actual codec
//! (Vorbis/Opus/MP3) are rejected with a typed [`AudioDecodeError`] instead
//! of silently returning zeros.
//!
//! ## Wiring (later wave)
//!
//! The JS half (`decodeAudioData` host fn, `AudioBuffer` construction in the
//! prelude) is deliberately **not** touched here — `crates/cdp` and
//! `crates/jsrt` are owned by other waves. The seam-friendly entry points
//! for that work are:
//!
//! * [`decode_audio_data`] — `ArrayBuffer` bytes → [`AudioBuffer`].
//! * [`AudioBuffer::get_channel_data`] — `&[f32]` the host fn copies into a
//!   `Float32Array` (engine-agnostic; no `JsValue` leaks into this crate).
//! * [`AudioBuffer::sample_rate`] / [`AudioBuffer::length`] /
//!   [`AudioBuffer::number_of_channels`] — the three `AudioBuffer`
//!   attributes the JS constructor needs.

pub mod buffer;
pub mod decode;
pub mod resample;
pub mod wav;

pub use buffer::{AudioBuffer, AudioBufferError};
pub use decode::{decode_audio_data, decode_audio_data_with_format, AudioFormat};
pub use wav::decode_wav;

pub use decode::AudioDecodeError;

/// Maximum number of channels an [`AudioBuffer`] may hold. Matches the Web
/// Audio `AudioBuffer` constructor's `NotSupportedError` bound.
pub const MAX_AUDIO_CHANNELS: usize = 32;

/// Maximum number of frames (samples per channel) an [`AudioBuffer`] may
/// hold, and the maximum number of *decoded samples* (frames × channels) a
/// decoder may materialise. Guards hostile inputs: a 512 MB `data` chunk
/// claiming billions of frames fails before any allocation instead of
/// OOM-killing the host. 64 Mi samples is 256 MB of `f32` — far more than
/// any real-world `<audio>`/Web Audio payload this engine decodes.
pub const MAX_AUDIO_FRAMES: usize = 64 * 1024 * 1024;

/// Largest encoded WAV payload we will look at, in bytes.
pub const MAX_AUDIO_BYTES: usize = 256 * 1024 * 1024;
