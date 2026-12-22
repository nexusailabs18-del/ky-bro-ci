//! [`AudioBuffer`] — the engine-side model of a decoded audio buffer.
//!
//! Mirrors the Web Audio [`AudioBuffer`](https://www.w3.org/TR/webaudio/#AudioBuffer)
//! attribute/method surface closely enough that a prelude host fn can build
//! the JS object without inventing semantics:
//!
//! | Web Audio | here |
//! |-----------|------|
//! | `sampleRate` | [`AudioBuffer::sample_rate`] |
//! | `length` | [`AudioBuffer::length`] |
//! | `numberOfChannels` | [`AudioBuffer::number_of_channels`] |
//! | `duration` | [`AudioBuffer::duration`] |
//! | `getChannelData(i)` | [`AudioBuffer::get_channel_data`] / `..._mut` |
//! | `copyFromChannel(dst, i, start)` | [`AudioBuffer::copy_from_channel`] |
//! | `copyToChannel(src, i, start)` | [`AudioBuffer::copy_to_channel`] |
//!
//! Storage is **planar**: one `Vec<f32>` per channel, normalised to
//! `[-1.0, 1.0]`. That is both the Web Audio layout and the layout the
//! mixing/resampling helpers in [`crate::audio::resample`] want, so no
//! interleaving copy ever happens on the decode path.

use thiserror::Error;

use super::{MAX_AUDIO_CHANNELS, MAX_AUDIO_FRAMES};

/// Errors from [`AudioBuffer`] construction and channel access.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum AudioBufferError {
    #[error("channel index {index} out of range (buffer has {channels} channel(s))")]
    ChannelOutOfRange { index: usize, channels: usize },
    #[error("numberOfChannels must be 1..=32, got {0}")]
    InvalidChannelCount(usize),
    #[error("sampleRate must be finite and > 0, got {0}")]
    InvalidSampleRate(f64),
    #[error("length {0} exceeds the {MAX_AUDIO_FRAMES}-frame limit")]
    LengthTooLarge(usize),
    #[error("start index {start} out of range for a {length}-frame channel")]
    StartOutOfRange { start: usize, length: usize },
}

/// A decoded audio buffer: `channels` planar `f32` arrays of `length`
/// frames each, sampled at `sample_rate` Hz.
///
/// All sample values are normalised to `[-1.0, 1.0]` (the Web Audio
/// convention), regardless of the source bit depth.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioBuffer {
    sample_rate: f64,
    /// Planar channel data, `channels` vectors of exactly `length` frames.
    channels: Vec<Vec<f32>>,
}

impl AudioBuffer {
    /// Create a zero-filled buffer with `channels` channels, `length`
    /// frames and the given `sample_rate`.
    ///
    /// Validation is deliberately *safety*-only (channel count, finite
    /// positive rate, frame budget). The Web Audio constructor's stricter
    /// 8 kHz–96 kHz `sampleRate` range check belongs to the JS layer, so a
    /// decode of an unusual-but-legal rate (e.g. a 4 kHz test tone) still
    /// succeeds here.
    pub fn new(channels: usize, length: usize, sample_rate: f64) -> Result<Self, AudioBufferError> {
        if channels == 0 || channels > MAX_AUDIO_CHANNELS {
            return Err(AudioBufferError::InvalidChannelCount(channels));
        }
        if !sample_rate.is_finite() || sample_rate <= 0.0 {
            return Err(AudioBufferError::InvalidSampleRate(sample_rate));
        }
        if length > MAX_AUDIO_FRAMES {
            return Err(AudioBufferError::LengthTooLarge(length));
        }
        Ok(Self {
            sample_rate,
            channels: vec![vec![0.0; length]; channels],
        })
    }

    /// Build a buffer from already-planar channel data.
    ///
    /// Every channel must have the same length; the first channel's length
    /// becomes the buffer length. Used by the decoders, which produce
    /// planar data directly.
    pub fn from_planar(
        sample_rate: f64,
        channels: Vec<Vec<f32>>,
    ) -> Result<Self, AudioBufferError> {
        if channels.is_empty() || channels.len() > MAX_AUDIO_CHANNELS {
            return Err(AudioBufferError::InvalidChannelCount(channels.len()));
        }
        if !sample_rate.is_finite() || sample_rate <= 0.0 {
            return Err(AudioBufferError::InvalidSampleRate(sample_rate));
        }
        let length = channels[0].len();
        if length > MAX_AUDIO_FRAMES {
            return Err(AudioBufferError::LengthTooLarge(length));
        }
        if channels.iter().any(|c| c.len() != length) {
            return Err(AudioBufferError::InvalidChannelCount(channels.len()));
        }
        Ok(Self {
            sample_rate,
            channels,
        })
    }

    /// Sample rate in Hz.
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// Number of frames (samples per channel).
    pub fn length(&self) -> usize {
        self.channels.first().map_or(0, |c| c.len())
    }

    /// Number of channels.
    pub fn number_of_channels(&self) -> usize {
        self.channels.len()
    }

    /// Duration in seconds (`length / sampleRate`).
    pub fn duration(&self) -> f64 {
        self.length() as f64 / self.sample_rate
    }

    /// Borrow one channel's samples (`getChannelData`).
    pub fn get_channel_data(&self, channel: usize) -> Result<&[f32], AudioBufferError> {
        self.channels.get(channel).map(|c| c.as_slice()).ok_or(
            AudioBufferError::ChannelOutOfRange {
                index: channel,
                channels: self.channels.len(),
            },
        )
    }

    /// Mutably borrow one channel's samples.
    pub fn get_channel_data_mut(&mut self, channel: usize) -> Result<&mut [f32], AudioBufferError> {
        let channels = self.channels.len();
        self.channels
            .get_mut(channel)
            .map(|c| c.as_mut_slice())
            .ok_or(AudioBufferError::ChannelOutOfRange {
                index: channel,
                channels,
            })
    }

    /// Copy out of a channel (`copyFromChannel`).
    ///
    /// Copies `min(destination.len(), length - start)` frames starting at
    /// `start`; a short destination is legal (Web Audio clamps rather than
    /// throwing), a `start` past the end is not.
    pub fn copy_from_channel(
        &self,
        destination: &mut [f32],
        channel: usize,
        start: usize,
    ) -> Result<usize, AudioBufferError> {
        let src = self.get_channel_data(channel)?;
        if start > src.len() {
            return Err(AudioBufferError::StartOutOfRange {
                start,
                length: src.len(),
            });
        }
        let count = destination.len().min(src.len() - start);
        destination[..count].copy_from_slice(&src[start..start + count]);
        Ok(count)
    }

    /// Copy into a channel (`copyToChannel`).
    ///
    /// Copies `min(source.len(), length - start)` frames starting at
    /// `start`; a source longer than the remaining channel space is
    /// truncated, matching Web Audio.
    pub fn copy_to_channel(
        &mut self,
        source: &[f32],
        channel: usize,
        start: usize,
    ) -> Result<usize, AudioBufferError> {
        let dst = self.get_channel_data_mut(channel)?;
        if start > dst.len() {
            return Err(AudioBufferError::StartOutOfRange {
                start,
                length: dst.len(),
            });
        }
        let count = source.len().min(dst.len() - start);
        dst[start..start + count].copy_from_slice(&source[..count]);
        Ok(count)
    }

    /// All channels, planar (borrowed). Useful for host fns that need to
    /// hand every channel to JS at once.
    pub fn channels(&self) -> &[Vec<f32>] {
        &self.channels
    }

    /// Take ownership of the planar channel data.
    pub fn into_channels(self) -> Vec<Vec<f32>> {
        self.channels
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf(channels: Vec<Vec<f32>>, rate: f64) -> AudioBuffer {
        AudioBuffer::from_planar(rate, channels).expect("buffer")
    }

    #[test]
    fn new_is_zero_filled() {
        let b = AudioBuffer::new(2, 4, 44_100.0).expect("new");
        assert_eq!(b.number_of_channels(), 2);
        assert_eq!(b.length(), 4);
        assert_eq!(b.sample_rate(), 44_100.0);
        assert_eq!(b.get_channel_data(0).unwrap(), &[0.0, 0.0, 0.0, 0.0]);
        assert_eq!(b.get_channel_data(1).unwrap(), &[0.0, 0.0, 0.0, 0.0]);
        assert!((b.duration() - 4.0 / 44_100.0).abs() < 1e-15);
    }

    #[test]
    fn new_rejects_bad_shapes() {
        assert_eq!(
            AudioBuffer::new(0, 4, 44_100.0).unwrap_err(),
            AudioBufferError::InvalidChannelCount(0)
        );
        assert_eq!(
            AudioBuffer::new(33, 4, 44_100.0).unwrap_err(),
            AudioBufferError::InvalidChannelCount(33)
        );
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(AudioBuffer::new(1, 4, bad).is_err(), "rate {bad}");
        }
        assert!(AudioBuffer::new(1, MAX_AUDIO_FRAMES + 1, 44_100.0).is_err());
        // A large-but-legal buffer still allocates.
        assert!(AudioBuffer::new(1, 1 << 20, 44_100.0).is_ok());
    }

    #[test]
    fn from_planar_rejects_ragged_channels() {
        let e = AudioBuffer::from_planar(44_100.0, vec![vec![0.0; 4], vec![0.0; 3]]).unwrap_err();
        assert_eq!(e, AudioBufferError::InvalidChannelCount(2));
        assert!(AudioBuffer::from_planar(44_100.0, vec![]).is_err());
    }

    #[test]
    fn get_channel_data_reports_out_of_range() {
        let b = buf(vec![vec![0.5]], 44_100.0);
        let e = b.get_channel_data(1).unwrap_err();
        assert_eq!(
            e,
            AudioBufferError::ChannelOutOfRange {
                index: 1,
                channels: 1
            }
        );
        let e = b.get_channel_data(99).unwrap_err();
        assert_eq!(
            e,
            AudioBufferError::ChannelOutOfRange {
                index: 99,
                channels: 1
            }
        );
    }

    #[test]
    fn get_channel_data_mut_writes_through() {
        let mut b = buf(vec![vec![0.0; 3], vec![1.0; 3]], 44_100.0);
        b.get_channel_data_mut(1).unwrap()[2] = -0.25;
        assert_eq!(b.get_channel_data(1).unwrap()[2], -0.25);
        assert!(b.get_channel_data_mut(2).is_err());
    }

    #[test]
    fn copy_from_channel_full_and_partial() {
        let b = buf(vec![vec![0.0, 0.25, 0.5, 0.75, 1.0]], 44_100.0);

        // Full channel.
        let mut dst = vec![0.0f32; 5];
        assert_eq!(b.copy_from_channel(&mut dst, 0, 0).unwrap(), 5);
        assert_eq!(dst, vec![0.0, 0.25, 0.5, 0.75, 1.0]);

        // Short destination: clamped, not an error.
        let mut short = vec![0.0f32; 2];
        assert_eq!(b.copy_from_channel(&mut short, 0, 1).unwrap(), 2);
        assert_eq!(short, vec![0.25, 0.5]);

        // start == length copies nothing.
        let mut empty = vec![9.0f32; 1];
        assert_eq!(b.copy_from_channel(&mut empty, 0, 5).unwrap(), 0);
        assert_eq!(empty, vec![9.0]);

        // start past the end is an error.
        let mut dst = vec![0.0f32; 1];
        assert_eq!(
            b.copy_from_channel(&mut dst, 0, 6).unwrap_err(),
            AudioBufferError::StartOutOfRange {
                start: 6,
                length: 5
            }
        );
        // Bad channel index is an error too.
        assert!(b.copy_from_channel(&mut dst, 3, 0).is_err());
    }

    #[test]
    fn copy_to_channel_full_and_truncating() {
        let mut b = AudioBuffer::new(1, 4, 44_100.0).unwrap();

        assert_eq!(b.copy_to_channel(&[0.1, 0.2, 0.3, 0.4], 0, 0).unwrap(), 4);
        assert_eq!(b.get_channel_data(0).unwrap(), &[0.1, 0.2, 0.3, 0.4]);

        // Overwrite the tail.
        assert_eq!(b.copy_to_channel(&[-0.5, -0.6], 0, 2).unwrap(), 2);
        assert_eq!(b.get_channel_data(0).unwrap(), &[0.1, 0.2, -0.5, -0.6]);

        // A source longer than the remaining space is truncated.
        assert_eq!(b.copy_to_channel(&[9.0, 9.0, 9.0], 0, 3).unwrap(), 1);
        assert_eq!(b.get_channel_data(0).unwrap()[3], 9.0);

        // start == length is a no-op; past the end is an error.
        assert_eq!(b.copy_to_channel(&[1.0], 0, 4).unwrap(), 0);
        assert_eq!(
            b.copy_to_channel(&[1.0], 0, 5).unwrap_err(),
            AudioBufferError::StartOutOfRange {
                start: 5,
                length: 4
            }
        );
        assert!(b.copy_to_channel(&[1.0], 1, 0).is_err());
    }

    #[test]
    fn channels_and_into_channels_expose_planar_data() {
        let b = buf(vec![vec![0.1, 0.2], vec![-0.1, -0.2]], 8_000.0);
        assert_eq!(b.channels().len(), 2);
        assert_eq!(b.channels()[1], vec![-0.1, -0.2]);
        let owned = b.into_channels();
        assert_eq!(owned, vec![vec![0.1, 0.2], vec![-0.1, -0.2]]);
    }

    #[test]
    fn clone_and_eq_compare_sample_data() {
        let a = buf(vec![vec![0.5]], 44_100.0);
        let b = a.clone();
        assert_eq!(a, b);
        let c = buf(vec![vec![0.5]], 48_000.0);
        assert_ne!(a, c);
    }
}
