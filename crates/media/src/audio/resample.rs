//! Tiny playback helpers: linear resampling and channel mixing.
//!
//! Web Audio's `AudioBufferSourceNode.playbackRate` needs samples at the
//! context rate rather than the buffer rate, and `ChannelMergerNode` /
//! `AnalyserNode` style consumers want a mono fold-down. Both are
//! deliberately **linear** (nearest-neighbour-free, no sinc window): this
//! is a browser engine's plumbing layer, not a mastering resampler, and the
//! spec only requires that playback not be audibly broken.

use thiserror::Error;

use super::buffer::{AudioBuffer, AudioBufferError};

/// Errors from the resampling helpers.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum ResampleError {
    #[error("sample rate must be finite and > 0, got {0}")]
    InvalidRate(f64),
    #[error("resampling to {to} Hz from {from} Hz would exceed the frame limit")]
    TooManyFrames { from: f64, to: usize },
}

/// Linearly resample one channel from `from_rate` to `to_rate` Hz.
///
/// * `to_rate == from_rate` returns a copy (bit-exact).
/// * Output length is `ceil(len * to_rate / from_rate)`, so upsampling
///   never loses the tail and downsampling never invents extra frames.
/// * The last input sample is held past the end (no wrap-around), which is
///   what a zero-order hold at the boundary does anyway.
pub fn resample_linear(
    input: &[f32],
    from_rate: f64,
    to_rate: f64,
) -> Result<Vec<f32>, ResampleError> {
    if !from_rate.is_finite() || from_rate <= 0.0 {
        return Err(ResampleError::InvalidRate(from_rate));
    }
    if !to_rate.is_finite() || to_rate <= 0.0 {
        return Err(ResampleError::InvalidRate(to_rate));
    }
    if input.is_empty() {
        return Ok(Vec::new());
    }

    let ratio = to_rate / from_rate;
    let out_len = ((input.len() as f64) * ratio).ceil().max(1.0) as usize;
    if out_len > super::MAX_AUDIO_FRAMES {
        return Err(ResampleError::TooManyFrames {
            from: from_rate,
            to: out_len,
        });
    }

    let last = input.len() - 1;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 / ratio;
        let idx = pos.floor() as usize;
        let frac = (pos - idx as f64) as f32;
        let a = input[idx.min(last)];
        let b = input[(idx + 1).min(last)];
        out.push(a + (b - a) * frac);
    }
    Ok(out)
}

/// Resample every channel of a buffer to `new_rate` Hz.
///
/// Channel count is preserved; the result is a fresh [`AudioBuffer`] whose
/// `sample_rate` is `new_rate`.
pub fn resample_buffer(buffer: &AudioBuffer, new_rate: f64) -> Result<AudioBuffer, ResampleError> {
    if !new_rate.is_finite() || new_rate <= 0.0 {
        return Err(ResampleError::InvalidRate(new_rate));
    }
    let mut channels = Vec::with_capacity(buffer.number_of_channels());
    for ch in buffer.channels() {
        channels.push(resample_linear(ch, buffer.sample_rate(), new_rate)?);
    }
    AudioBuffer::from_planar(new_rate, channels).map_err(|e| match e {
        AudioBufferError::InvalidChannelCount(_) => ResampleError::InvalidRate(new_rate),
        AudioBufferError::InvalidSampleRate(r) => ResampleError::InvalidRate(r),
        AudioBufferError::LengthTooLarge(n) => ResampleError::TooManyFrames {
            from: buffer.sample_rate(),
            to: n,
        },
        // `from_planar` never indexes a channel, so these cannot happen.
        AudioBufferError::ChannelOutOfRange { .. } | AudioBufferError::StartOutOfRange { .. } => {
            ResampleError::InvalidRate(new_rate)
        }
    })
}

/// Fold every channel down to one mono channel (equal-weight average).
///
/// This is the mixing half of the helper: `ChannelMergerNode`-style
/// consumers and `AnalyserNode` both want a single stream, and averaging
/// (rather than summing) keeps the result inside `[-1.0, 1.0]`.
pub fn mix_down_to_mono(buffer: &AudioBuffer) -> Vec<f32> {
    let len = buffer.length();
    let mut mono = vec![0.0f32; len];
    if buffer.number_of_channels() == 0 || len == 0 {
        return mono;
    }
    for ch in buffer.channels() {
        for (i, s) in ch.iter().enumerate() {
            mono[i] += *s;
        }
    }
    let n = buffer.number_of_channels() as f32;
    for s in mono.iter_mut() {
        *s /= n;
    }
    mono
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer(channels: Vec<Vec<f32>>, rate: f64) -> AudioBuffer {
        AudioBuffer::from_planar(rate, channels).expect("buffer")
    }

    #[test]
    fn identity_rate_is_bit_exact() {
        let input: Vec<f32> = (0..64).map(|i| (i as f32 - 32.0) / 32.0).collect();
        let out = resample_linear(&input, 44_100.0, 44_100.0).expect("resample");
        assert_eq!(out, input);
    }

    #[test]
    fn constant_signal_survives_any_rate() {
        let input = vec![0.25f32; 100];
        for to in [8_000.0, 22_050.0, 44_100.0, 48_000.0, 96_000.0] {
            let out = resample_linear(&input, 44_100.0, to).expect("resample");
            assert!(out.iter().all(|s| (*s - 0.25).abs() < 1e-6), "rate {to}");
        }
    }

    #[test]
    fn upsampling_a_ramp_stays_a_ramp() {
        // 0,1,2,3 at 2 Hz → 4 Hz gives 0,0.5,1,1.5,2,2.5,3,3: the ramp is
        // exact up to the last input sample, which is then held (linear
        // interpolation cannot extrapolate past the end).
        let input = vec![0.0f32, 1.0, 2.0, 3.0];
        let out = resample_linear(&input, 2.0, 4.0).expect("resample");
        assert_eq!(out.len(), 8);
        for (i, v) in out.iter().enumerate() {
            let want = (i as f32 * 0.5).min(3.0);
            assert!((v - want).abs() < 1e-6, "sample {i}: {v} want {want}");
        }
    }

    #[test]
    fn downsampling_a_ramp_stays_a_ramp() {
        // 0..8 at 8 Hz → 4 Hz must give 0,2,4,6.
        let input: Vec<f32> = (0..8).map(|i| i as f32).collect();
        let out = resample_linear(&input, 8.0, 4.0).expect("resample");
        assert_eq!(out, vec![0.0, 2.0, 4.0, 6.0]);
    }

    #[test]
    fn output_length_follows_ratio() {
        let input = vec![0.0f32; 1_000];
        assert_eq!(
            resample_linear(&input, 48_000.0, 24_000.0).unwrap().len(),
            500
        );
        assert_eq!(
            resample_linear(&input, 48_000.0, 96_000.0).unwrap().len(),
            2_000
        );
        assert_eq!(
            resample_linear(&input, 44_100.0, 22_050.0).unwrap().len(),
            500
        );
        // Odd ratio rounds up, never truncating the tail.
        assert_eq!(resample_linear(&input, 3.0, 2.0).unwrap().len(), 667);
    }

    #[test]
    fn empty_input_resamples_to_empty() {
        assert!(resample_linear(&[], 44_100.0, 48_000.0).unwrap().is_empty());
    }

    #[test]
    fn single_sample_is_held() {
        let out = resample_linear(&[0.5], 44_100.0, 48_000.0).expect("resample");
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], 0.5);
        assert_eq!(out[1], 0.5);
    }

    #[test]
    fn resample_buffer_preserves_channels_and_sets_rate() {
        let buf = buffer(
            vec![vec![0.0, 0.5, 1.0, 0.5], vec![-1.0, -0.5, 0.0, 0.5]],
            8_000.0,
        );
        let out = resample_buffer(&buf, 16_000.0).expect("resample");
        assert_eq!(out.number_of_channels(), 2);
        assert_eq!(out.sample_rate(), 16_000.0);
        assert_eq!(out.length(), 8);
        let l = out.get_channel_data(0).unwrap();
        assert!((l[0] - 0.0).abs() < 1e-6);
        assert!((l[2] - 0.5).abs() < 1e-6);
        assert!((l[4] - 1.0).abs() < 1e-6);
        let r = out.get_channel_data(1).unwrap();
        assert!((r[0] + 1.0).abs() < 1e-6);
        assert!((r[4] - 0.0).abs() < 1e-6);
    }

    #[test]
    fn resample_buffer_identity_is_exact() {
        let buf = buffer(vec![vec![0.1, -0.2, 0.3]], 44_100.0);
        let out = resample_buffer(&buf, 44_100.0).expect("resample");
        assert_eq!(out.get_channel_data(0).unwrap(), &[0.1, -0.2, 0.3]);
    }

    #[test]
    fn mix_down_averages_channels() {
        let buf = buffer(vec![vec![1.0, 0.0, -1.0], vec![-1.0, 1.0, 1.0]], 44_100.0);
        let mono = mix_down_to_mono(&buf);
        assert_eq!(mono, vec![0.0, 0.5, 0.0]);
    }

    #[test]
    fn mix_down_mono_is_identity() {
        let buf = buffer(vec![vec![0.25, -0.5]], 44_100.0);
        assert_eq!(mix_down_to_mono(&buf), vec![0.25, -0.5]);
    }

    #[test]
    fn mix_down_empty_is_empty() {
        let buf = buffer(vec![Vec::new(), Vec::new()], 44_100.0);
        assert!(mix_down_to_mono(&buf).is_empty());
    }

    #[test]
    fn invalid_rates_are_rejected() {
        let input = vec![0.0f32; 4];
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(
                resample_linear(&input, bad, 44_100.0).is_err(),
                "from {bad}"
            );
            assert!(resample_linear(&input, 44_100.0, bad).is_err(), "to {bad}");
        }
        let buf = buffer(vec![vec![0.0; 4]], 44_100.0);
        assert!(resample_buffer(&buf, 0.0).is_err());
    }
}
