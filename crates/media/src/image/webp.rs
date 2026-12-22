//! WebP decoding — `image-webp` (pure Rust, image-rs) (KYVELIX-W141A).
//!
//! Before this module WebP was dimensions-only: [`super::dims_from_bytes`]
//! could read the VP8 / VP8L / VP8X headers but [`super::decode`] had no
//! pixels to hand to `<img>`, `drawImage` or a WebGL texture upload.
//!
//! Coverage:
//!
//! | container | codec | alpha | notes |
//! |-----------|-------|-------|-------|
//! | simple    | VP8   | no    | lossy keyframe |
//! | simple    | VP8L  | yes   | lossless, alpha bit in the VP8L header |
//! | extended  | VP8X + VP8 (+ ALPH) | yes | lossy with an uncompressed or VP8L-compressed alpha plane |
//! | extended  | VP8X + VP8L | yes | lossless inside the extended container |
//! | extended  | VP8X + ANMF | yes | animated: first frame only, like `<img>` |
//!
//! ICC / EXIF / XMP metadata chunks are skipped (the pixel path never needs
//! them); `WebPDecoder::icc_profile` & friends stay available to callers that
//! want them.
//!
//! Output is straight (non-premultiplied) RGBA8, row-major, top-left origin —
//! the same layout [`super::decode::DecodedImage`] promises everywhere else.

use std::io::Cursor;

use image_webp::DecodingError;

use super::decode::{check_budget, corrupt, DecodeError, DecodedImage, MAX_DECODE_PIXELS};

/// Decode a WebP (VP8 / VP8L / VP8X) byte stream into straight RGBA8.
///
/// The first frame only — animated WebP composites down to frame 0, matching
/// `<img>` intrinsic-size semantics.
pub(crate) fn decode_webp(data: &[u8]) -> Result<DecodedImage, DecodeError> {
    let mut decoder =
        image_webp::WebPDecoder::new(Cursor::new(data)).map_err(map_decoding_error)?;

    // Bound the ICC/EXIF/XMP reads; the pixel buffer is bounded by
    // `check_budget` below (the crate's own limit is advisory).
    decoder.set_memory_limit(MAX_DECODE_PIXELS as usize * 4);

    let (width, height) = decoder.dimensions();
    check_budget(width, height)?;

    let has_alpha = decoder.has_alpha();
    let channels = if has_alpha { 4 } else { 3 };
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(channels))
        .ok_or_else(|| corrupt("WebP", "pixel count overflow"))?;

    let out_len = decoder
        .output_buffer_size()
        .ok_or_else(|| corrupt("WebP", "output buffer size overflow"))?;
    if out_len != expected {
        return Err(corrupt(
            "WebP",
            format!("decoder wants {out_len} bytes, expected {expected}"),
        ));
    }

    let mut buf = vec![0u8; out_len];
    decoder.read_image(&mut buf).map_err(map_decoding_error)?;

    // `read_image` hands back RGB8 for opaque images and RGBA8 otherwise.
    if has_alpha {
        return Ok(DecodedImage {
            width,
            height,
            rgba: buf,
        });
    }

    let pixels = width as usize * height as usize;
    let mut rgba = vec![0u8; pixels * 4];
    for i in 0..pixels {
        rgba[i * 4..i * 4 + 3].copy_from_slice(&buf[i * 3..i * 3 + 3]);
        rgba[i * 4 + 3] = 255;
    }
    Ok(DecodedImage {
        width,
        height,
        rgba,
    })
}

/// Turn an `image-webp` failure into our typed [`DecodeError`].
///
/// A structurally valid stream the codec refuses (an inter-frame VP8 frame,
/// say) is reported as corrupt data rather than "no decoder for this format":
/// WebP *is* decodable, this particular stream is not.
fn map_decoding_error(err: DecodingError) -> DecodeError {
    match err {
        DecodingError::UnsupportedFeature(detail) => {
            corrupt("WebP", format!("unsupported feature: {detail}"))
        }
        other => DecodeError::Corrupt {
            format: "WebP",
            detail: other.to_string(),
        },
    }
}
