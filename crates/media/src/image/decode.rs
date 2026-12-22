//! Real pixel decode: encoded image bytes → straight RGBA8 (KYVELIX-W115A).
//!
//! Before this module the engine could only read *dimensions* out of an image
//! header ([`super::dims_from_bytes`]); `<img>`, `drawImage` and WebGL texture
//! upload had no pixels to work with. [`decode`] closes that gap:
//!
//! ```text
//!  encoded bytes ──▶ decode() ──▶ DecodedImage { width, height, rgba }
//!                                        │
//!                                        ├─▶ canvas2d::ImageSource (premultiply once)
//!                                        └─▶ gl::Texture (straight RGBA8)
//! ```
//!
//! ## Format support
//!
//! | format | decode | backend |
//! |--------|--------|---------|
//! | PNG    | yes    | `png` crate (already in the workspace `Cargo.lock`) |
//! | JPEG   | yes    | `jpeg-decoder` crate (new dep, pure Rust, no transitive deps) |
//! | GIF    | yes    | in-tree LZW decoder ([`super::gif`]) |
//! | BMP    | yes    | in-tree decoder ([`super::bmp`]) |
//! | ICO    | yes    | entry extraction → PNG or BMP path |
//! | WebP   | yes    | `image-webp` crate (VP8 / VP8L / VP8X, see [`super::webp`]) |
//!
//! Output is always **straight (non-premultiplied) RGBA8**, row-major,
//! top-left origin — the layout `ImageSource::from_straight_rgba` and
//! `gl::Texture` expect. Only the first frame of an animated image (APNG /
//! GIF) is decoded, matching `<img>` intrinsic-size semantics.

use std::io::Cursor;
use thiserror::Error;

/// Largest image we will decode, in pixels. Mirrors
/// [`crate::canvas2d::image::MAX_IMAGE_PIXELS`] so a decoded image always
/// fits a canvas slot; hostile inputs fail before any allocation.
pub const MAX_DECODE_PIXELS: u64 = 4_194_304;

/// Encoded image formats we recognise by signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Gif,
    Bmp,
    WebP,
    Ico,
    Unknown,
}

impl std::fmt::Display for ImageFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

impl ImageFormat {
    /// Short lowercase label, for logs and error messages.
    pub fn label(self) -> &'static str {
        match self {
            ImageFormat::Png => "png",
            ImageFormat::Jpeg => "jpeg",
            ImageFormat::Gif => "gif",
            ImageFormat::Bmp => "bmp",
            ImageFormat::WebP => "webp",
            ImageFormat::Ico => "ico",
            ImageFormat::Unknown => "unknown",
        }
    }

    /// True when [`decode`] can produce real pixels for this format.
    pub fn decodes(self) -> bool {
        matches!(
            self,
            ImageFormat::Png
                | ImageFormat::Jpeg
                | ImageFormat::Gif
                | ImageFormat::Bmp
                | ImageFormat::Ico
                | ImageFormat::WebP
        )
    }
}

/// A decoded image: dimensions plus tightly packed straight RGBA8 pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    /// Straight (non-premultiplied) RGBA8, row-major, top-left origin.
    /// Always `width * height * 4` bytes.
    pub rgba: Vec<u8>,
}

impl DecodedImage {
    /// Build from parts, validating the buffer length and the pixel budget.
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Result<Self, DecodeError> {
        if width == 0 || height == 0 {
            return Err(DecodeError::Corrupt {
                format: "image",
                detail: "zero dimension".into(),
            });
        }
        check_budget(width, height)?;
        let need = width as usize * height as usize * 4;
        if rgba.len() != need {
            return Err(DecodeError::Corrupt {
                format: "image",
                detail: format!("rgba buffer is {} bytes, expected {need}", rgba.len()),
            });
        }
        Ok(Self {
            width,
            height,
            rgba,
        })
    }

    /// Intrinsic dimensions (same numbers [`super::dims_from_bytes`] reports).
    pub fn dims(&self) -> super::ImageDims {
        super::ImageDims::new(self.width, self.height)
    }

    /// Straight RGBA8 slice (no copy).
    pub fn pixels(&self) -> &[u8] {
        &self.rgba
    }

    /// Consume into the straight RGBA8 buffer.
    pub fn into_rgba(self) -> Vec<u8> {
        self.rgba
    }
}

/// Why a decode failed.
#[derive(Debug, Error)]
pub enum DecodeError {
    /// The bytes are not an image we recognise.
    #[error("unrecognized image format")]
    Unsupported,
    /// Recognised, but this engine has no pixel decoder for it.
    #[error("{0} decoding is not supported (dimensions only)")]
    UnsupportedFormat(ImageFormat),
    /// Malformed or truncated data for a known format.
    #[error("corrupt {format} data: {detail}")]
    Corrupt {
        format: &'static str,
        detail: String,
    },
    /// The image exceeds [`MAX_DECODE_PIXELS`].
    #[error("image too large: {width}x{height}")]
    TooLarge { width: u32, height: u32 },
}

pub(crate) fn corrupt(format: &'static str, detail: impl Into<String>) -> DecodeError {
    DecodeError::Corrupt {
        format,
        detail: detail.into(),
    }
}

/// Reject images whose pixel count would blow the decode budget.
pub(crate) fn check_budget(width: u32, height: u32) -> Result<(), DecodeError> {
    let pixels = width as u64 * height as u64;
    if pixels > MAX_DECODE_PIXELS {
        return Err(DecodeError::TooLarge { width, height });
    }
    Ok(())
}

/// Sniff the encoded format from the leading bytes (same signatures
/// [`super::dims_from_bytes`] understands).
pub fn decode_format(data: &[u8]) -> ImageFormat {
    if data.len() >= 8 && data.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        return ImageFormat::Png;
    }
    if data.len() >= 3 && data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return ImageFormat::Jpeg;
    }
    if data.len() >= 6 && (data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a")) {
        return ImageFormat::Gif;
    }
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return ImageFormat::WebP;
    }
    if data.len() >= 2 && data.starts_with(b"BM") {
        return ImageFormat::Bmp;
    }
    if data.len() >= 4 && data[0] == 0x00 && data[1] == 0x00 && (data[2] == 0x01 || data[2] == 0x02)
    {
        return ImageFormat::Ico;
    }
    ImageFormat::Unknown
}

/// Decode encoded image bytes into straight RGBA8.
///
/// Supports PNG, JPEG, GIF, BMP, ICO and WebP (see the module docs). Unknown
/// signatures return [`DecodeError::Unsupported`] — callers that only need
/// intrinsic size should use [`super::dims_from_bytes`] instead.
pub fn decode(data: &[u8]) -> Result<DecodedImage, DecodeError> {
    match decode_format(data) {
        ImageFormat::Png => decode_png(data),
        ImageFormat::Jpeg => decode_jpeg(data),
        ImageFormat::Gif => super::gif::decode_gif(data),
        ImageFormat::Bmp => super::bmp::decode_bmp(data),
        ImageFormat::Ico => decode_ico(data),
        ImageFormat::WebP => super::webp::decode_webp(data),
        ImageFormat::Unknown => Err(DecodeError::Unsupported),
    }
}

// ------------------------------------------------------------------ PNG

/// Decode PNG via the workspace-locked `png` crate. `EXPAND | STRIP_16`
/// normalises every colour type to 8-bit RGB/RGBA/gray/gray+alpha, which the
/// loop below widens to straight RGBA8.
fn decode_png(data: &[u8]) -> Result<DecodedImage, DecodeError> {
    use png::{ColorType, Transformations};

    let mut decoder = png::Decoder::new(Cursor::new(data));
    decoder.set_transformations(Transformations::EXPAND | Transformations::STRIP_16);
    // Keep the inflate working set inside our own pixel budget.
    decoder.set_limits(png::Limits {
        bytes: MAX_DECODE_PIXELS as usize * 4 + (1 << 20),
    });

    let mut reader = decoder
        .read_info()
        .map_err(|e| corrupt("PNG", e.to_string()))?;
    // APNG subframes can be smaller than the canvas; budget the canvas.
    let (cw, ch) = reader.info().size();
    check_budget(cw, ch)?;

    let mut buf = vec![0u8; reader.output_buffer_size()];
    let out = reader
        .next_frame(&mut buf)
        .map_err(|e| corrupt("PNG", e.to_string()))?;

    let channels = match out.color_type {
        ColorType::Rgba => 4,
        ColorType::Rgb => 3,
        ColorType::GrayscaleAlpha => 2,
        ColorType::Grayscale => 1,
        // EXPAND guarantees the palette is resolved before we see it.
        ColorType::Indexed => return Err(corrupt("PNG", "unexpected indexed output")),
    };
    let w = out.width as usize;
    let h = out.height as usize;
    check_budget(out.width, out.height)?;
    if out.line_size < w * channels {
        return Err(corrupt("PNG", "row stride shorter than the image width"));
    }

    let mut rgba = vec![0u8; w * h * 4];
    for row in 0..h {
        let src = &buf[row * out.line_size..row * out.line_size + w * channels];
        let dst = &mut rgba[row * w * 4..row * w * 4 + w * 4];
        for x in 0..w {
            let s = &src[x * channels..];
            let d = &mut dst[x * 4..x * 4 + 4];
            match channels {
                4 => d.copy_from_slice(&s[..4]),
                3 => {
                    d[..3].copy_from_slice(&s[..3]);
                    d[3] = 255;
                }
                2 => {
                    d[0] = s[0];
                    d[1] = s[0];
                    d[2] = s[0];
                    d[3] = s[1];
                }
                _ => {
                    d[0] = s[0];
                    d[1] = s[0];
                    d[2] = s[0];
                    d[3] = 255;
                }
            }
        }
    }
    Ok(DecodedImage {
        width: out.width,
        height: out.height,
        rgba,
    })
}

// ------------------------------------------------------------------ JPEG

/// Decode JPEG via `jpeg-decoder` (baseline, progressive, arithmetic and
/// 12-bit). Output is widened to straight RGBA8; CMYK is treated as the
/// Adobe-inverted variant (the common case on the web).
fn decode_jpeg(data: &[u8]) -> Result<DecodedImage, DecodeError> {
    use jpeg_decoder::PixelFormat;

    let mut decoder = jpeg_decoder::Decoder::new(Cursor::new(data));
    decoder.set_max_decoding_buffer_size(MAX_DECODE_PIXELS as usize * 4);
    let pixels = decoder
        .decode()
        .map_err(|e| corrupt("JPEG", e.to_string()))?;
    let info = decoder
        .info()
        .ok_or_else(|| corrupt("JPEG", "decoder reported no metadata"))?;
    let w = info.width as u32;
    let h = info.height as u32;
    check_budget(w, h)?;

    let mut rgba = vec![0u8; w as usize * h as usize * 4];
    let n = w as usize * h as usize;
    match info.pixel_format {
        PixelFormat::L8 => {
            for i in 0..n {
                let g = pixels[i];
                rgba[i * 4..i * 4 + 4].copy_from_slice(&[g, g, g, 255]);
            }
        }
        PixelFormat::L16 => {
            for i in 0..n {
                let g = (u16::from_ne_bytes([pixels[i * 2], pixels[i * 2 + 1]]) >> 8) as u8;
                rgba[i * 4..i * 4 + 4].copy_from_slice(&[g, g, g, 255]);
            }
        }
        PixelFormat::RGB24 => {
            for i in 0..n {
                rgba[i * 4..i * 4 + 4].copy_from_slice(&[
                    pixels[i * 3],
                    pixels[i * 3 + 1],
                    pixels[i * 3 + 2],
                    255,
                ]);
            }
        }
        PixelFormat::CMYK32 => {
            for i in 0..n {
                let (c, m, y, k) = (
                    pixels[i * 4],
                    pixels[i * 4 + 1],
                    pixels[i * 4 + 2],
                    pixels[i * 4 + 3],
                );
                // Adobe stores inverted CMYK; K is applied by the subtraction.
                let inv_k = 255 - k;
                let r = 255 - c.saturating_sub(inv_k);
                let g = 255 - m.saturating_sub(inv_k);
                let b = 255 - y.saturating_sub(inv_k);
                rgba[i * 4..i * 4 + 4].copy_from_slice(&[r, g, b, 255]);
            }
        }
    }
    Ok(DecodedImage {
        width: w,
        height: h,
        rgba,
    })
}

// ------------------------------------------------------------------ ICO

/// Decode an ICO/CUR by extracting its largest entry and running it through
/// the PNG or BMP path (an ICO entry is a PNG file or a headerless BMP DIB).
fn decode_ico(data: &[u8]) -> Result<DecodedImage, DecodeError> {
    if data.len() < 6 {
        return Err(corrupt("ICO", "truncated header"));
    }
    let count = u16::from_le_bytes([data[4], data[5]]) as usize;
    if count == 0 {
        return Err(corrupt("ICO", "no entries"));
    }
    if data.len() < 6 + count * 16 {
        return Err(corrupt("ICO", "truncated directory"));
    }

    // Largest entry wins (favicons are usually a single size anyway).
    let mut best: Option<(usize, usize, usize)> = None; // (offset, size, area)
    for i in 0..count {
        let e = 6 + i * 16;
        let w = if data[e] == 0 { 256 } else { data[e] as usize };
        let h = if data[e + 1] == 0 {
            256
        } else {
            data[e + 1] as usize
        };
        let size =
            u32::from_le_bytes([data[e + 8], data[e + 9], data[e + 10], data[e + 11]]) as usize;
        let off =
            u32::from_le_bytes([data[e + 12], data[e + 13], data[e + 14], data[e + 15]]) as usize;
        if size == 0 || off + size > data.len() {
            continue;
        }
        let area = w * h;
        if best.is_none_or(|(_, _, b)| area > b) {
            best = Some((off, size, area));
        }
    }
    let (off, size, _) = best.ok_or_else(|| corrupt("ICO", "no usable entries"))?;
    let entry = &data[off..off + size];

    if entry.len() >= 8 && entry.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        return decode_png(entry);
    }
    super::bmp::decode_dib_ico(entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::vectors;

    #[test]
    fn format_sniffing() {
        assert_eq!(decode_format(vectors::PNG_2X2_RGBA), ImageFormat::Png);
        assert_eq!(decode_format(vectors::JPEG_1X1_GRAY), ImageFormat::Jpeg);
        assert_eq!(
            decode_format(vectors::GIF_2X2_TRANSPARENT),
            ImageFormat::Gif
        );
        assert_eq!(decode_format(vectors::BMP_2X2_24), ImageFormat::Bmp);
        assert_eq!(decode_format(vectors::ICO_2X2_PNG), ImageFormat::Ico);
        assert_eq!(
            decode_format(b"RIFF\x00\x00\x00\x00WEBPVP8 "),
            ImageFormat::WebP
        );
        assert_eq!(decode_format(b"\x00\x00\x01\x00"), ImageFormat::Ico);
        assert_eq!(decode_format(b"hello world"), ImageFormat::Unknown);
        assert_eq!(decode_format(b""), ImageFormat::Unknown);
    }

    #[test]
    fn png_rgba_round_trip() {
        let img = decode(vectors::PNG_2X2_RGBA).expect("decode");
        assert_eq!((img.width, img.height), (2, 2));
        assert_eq!(
            img.rgba,
            vec![
                255, 0, 0, 255, // red
                0, 255, 0, 255, // green
                0, 0, 255, 255, // blue
                255, 255, 255, 128, // white @ 50%
            ]
        );
        assert_eq!(img.dims(), crate::image::ImageDims::new(2, 2));
    }

    #[test]
    fn png_rgb_is_opaque() {
        let img = decode(vectors::PNG_2X2_RGB).expect("decode");
        assert_eq!(
            img.rgba,
            vec![
                10, 20, 30, 255, 40, 50, 60, 255, //
                70, 80, 90, 255, 100, 110, 120, 255,
            ]
        );
    }

    #[test]
    fn png_palette_expands() {
        let img = decode(vectors::PNG_2X2_PALETTE).expect("decode");
        assert_eq!(
            img.rgba,
            vec![
                255, 0, 0, 255, 0, 0, 255, 255, //
                0, 0, 255, 255, 255, 0, 0, 255,
            ]
        );
    }

    #[test]
    fn png_grayscale_and_gray_alpha() {
        let img = decode(vectors::PNG_2X2_GRAY).expect("decode");
        assert_eq!(
            img.rgba,
            vec![
                0, 0, 0, 255, 64, 64, 64, 255, //
                128, 128, 128, 255, 255, 255, 255, 255,
            ]
        );
        let img = decode(vectors::PNG_2X2_GRAY_ALPHA).expect("decode");
        assert_eq!(&img.rgba[0..4], &[10, 10, 10, 20]);
        assert_eq!(&img.rgba[12..16], &[70, 70, 70, 80]);
    }

    #[test]
    fn png_16_bit_strips_to_the_high_byte() {
        let img = decode(vectors::PNG_2X2_16BIT).expect("decode");
        assert_eq!(&img.rgba[0..4], &[0x12, 0x56, 0x9A, 0xDE]);
        assert_eq!(&img.rgba[4..8], &[0x01, 0x03, 0x05, 0x07]);
    }

    #[test]
    fn png_larger_image_keeps_row_order() {
        let img = decode(vectors::PNG_16X16_RGB).expect("decode");
        assert_eq!((img.width, img.height), (16, 16));
        for y in 0..16u32 {
            for x in 0..16u32 {
                let o = ((y * 16 + x) * 4) as usize;
                assert_eq!(
                    &img.rgba[o..o + 4],
                    &[x as u8 * 16, y as u8 * 16, (x * y) as u8, 255],
                    "pixel ({x},{y})"
                );
            }
        }
    }

    #[test]
    fn jpeg_grayscale_is_flat_mid_grey() {
        let img = decode(vectors::JPEG_1X1_GRAY).expect("decode");
        assert_eq!((img.width, img.height), (1, 1));
        assert_eq!(img.rgba, vec![128, 128, 128, 255]);
    }

    #[test]
    fn jpeg_rgb_dimensions_and_opacity() {
        let img = decode(vectors::JPEG_16X16_RGB).expect("decode");
        assert_eq!((img.width, img.height), (16, 16));
        assert_eq!(img.rgba.len(), 16 * 16 * 4);
        // All-zero coefficients -> level 128 in every channel.
        assert!(img.rgba.chunks(4).all(|p| p == [128, 128, 128, 255]));
    }

    #[test]
    fn ico_extracts_the_png_entry() {
        let img = decode(vectors::ICO_2X2_PNG).expect("decode");
        assert_eq!((img.width, img.height), (2, 2));
        assert_eq!(&img.rgba[0..4], &[255, 0, 0, 255]);
        assert_eq!(&img.rgba[12..16], &[255, 255, 255, 128]);
    }

    #[test]
    fn ico_extracts_the_dib_entry_with_its_and_mask() {
        let img = decode(vectors::ICO_2X2_BMP).expect("decode");
        assert_eq!((img.width, img.height), (2, 2));
        assert_eq!(&img.rgba[0..4], &[255, 0, 0, 255]); // (0,0) opaque
        assert_eq!(&img.rgba[4..8], &[0, 255, 0, 0]); // (1,0) AND bit set
        assert_eq!(&img.rgba[8..12], &[0, 0, 255, 0]); // (0,1) AND bit set
        assert_eq!(&img.rgba[12..16], &[255, 255, 255, 0]); // (1,1) AND bit set
    }

    #[test]
    fn unknown_format_is_rejected() {
        assert_eq!(
            decode(b"this is definitely not an image at all")
                .unwrap_err()
                .to_string(),
            "unrecognized image format"
        );
        assert_eq!(
            decode(b"GIF89a\x01\x00").unwrap_err().to_string(),
            "corrupt GIF data: truncated header"
        );
    }

    // --- WebP (KYVELIX-W141A) -------------------------------------------------

    /// Every WebP vector is 16x16, so the reference RGBA is 1024 bytes.
    fn assert_matches_reference(vector: &[u8], reference: &[u8]) {
        let img = decode(vector).expect("decode webp");
        assert_eq!((img.width, img.height), (16, 16));
        assert_eq!(img.rgba.len(), 16 * 16 * 4);
        assert_eq!(
            img.rgba, reference,
            "decoded pixels differ from the libwebp reference"
        );
        // `dims_from_bytes` must agree with the real decoder.
        assert_eq!(
            crate::image::dims_from_bytes(vector).expect("dims"),
            crate::image::ImageDims::new(16, 16)
        );
    }

    #[test]
    fn webp_lossy_vp8_decodes() {
        assert_matches_reference(vectors::WEBP_VP8_16X16, vectors::WEBP_VP8_16X16_REF_RGBA);
    }

    #[test]
    fn webp_lossless_vp8l_decodes() {
        assert_matches_reference(vectors::WEBP_VP8L_16X16, vectors::WEBP_VP8L_16X16_REF_RGBA);
    }

    #[test]
    fn webp_extended_lossless_decodes() {
        assert_matches_reference(
            vectors::WEBP_VP8X_16X16_LOSSLESS,
            vectors::WEBP_VP8L_16X16_REF_RGBA,
        );
    }

    #[test]
    fn webp_alpha_is_preserved_not_flattened() {
        // VP8L carries alpha inside the lossless bitstream.
        let img = decode(vectors::WEBP_VP8L_16X16_ALPHA).expect("decode");
        assert_eq!((img.width, img.height), (16, 16));
        assert_eq!(img.rgba.len(), 16 * 16 * 4);
        // The source alpha ramp is (x * 16 + y * 4) & 0xFF.
        for y in 0..16u32 {
            for x in 0..16u32 {
                let o = ((y * 16 + x) * 4) as usize;
                assert_eq!(
                    img.rgba[o + 3],
                    (x * 16 + y * 4) as u8,
                    "alpha at ({x},{y})"
                );
            }
        }
        assert_eq!(&img.rgba[0..4], &[0, 0, 0, 0]);

        // VP8X + ALPH: the alpha plane is a separate chunk, RGB comes from VP8.
        let img = decode(vectors::WEBP_VP8X_16X16_ALPHA).expect("decode");
        assert_eq!(img.rgba, vectors::WEBP_VP8X_16X16_ALPHA_REF_RGBA);
        for y in 0..16u32 {
            for x in 0..16u32 {
                let o = ((y * 16 + x) * 4) as usize;
                assert_eq!(
                    img.rgba[o + 3],
                    (x * 16 + y * 4) as u8,
                    "alpha at ({x},{y})"
                );
            }
        }

        // VP8X + VP8L with alpha inside the VP8L stream.
        let img = decode(vectors::WEBP_VP8X_16X16_LOSSLESS_ALPHA).expect("decode");
        assert_eq!(img.rgba, vectors::WEBP_VP8X_16X16_LOSSLESS_ALPHA_REF_RGBA);
        for y in 0..16u32 {
            for x in 0..16u32 {
                let o = ((y * 16 + x) * 4) as usize;
                assert_eq!(
                    img.rgba[o + 3],
                    (x * 16 + y * 4) as u8,
                    "alpha at ({x},{y})"
                );
            }
        }
    }

    #[test]
    fn webp_opaque_images_are_fully_opaque() {
        let img = decode(vectors::WEBP_VP8_16X16).expect("decode");
        assert!(img.rgba.chunks(4).all(|p| p[3] == 255));
        let img = decode(vectors::WEBP_VP8L_16X16).expect("decode");
        assert!(img.rgba.chunks(4).all(|p| p[3] == 255));
    }

    #[test]
    fn webp_corrupt_input_is_a_typed_error_not_a_panic() {
        for (name, bad) in [
            ("truncated", vectors::WEBP_CORRUPT_TRUNCATED),
            ("not webp", vectors::WEBP_CORRUPT_NOT_WEBP),
            ("vp8 magic", vectors::WEBP_CORRUPT_VP8_MAGIC),
            ("vp8x body", vectors::WEBP_CORRUPT_VP8X_BODY),
        ] {
            let err = decode(bad).expect_err("corrupt webp must fail");
            assert!(
                matches!(err, DecodeError::Corrupt { .. }),
                "{name}: expected Corrupt, got {err:?}"
            );
            assert!(
                err.to_string().starts_with("corrupt WebP data:"),
                "{name}: {err}"
            );
        }
    }

    #[test]
    fn truncated_png_is_corrupt_not_panic() {
        let mut truncated = vectors::PNG_2X2_RGBA.to_vec();
        truncated.truncate(40);
        assert!(decode(&truncated).is_err());
    }

    #[test]
    fn decoded_image_validates_its_buffer() {
        assert!(DecodedImage::new(2, 2, vec![0; 15]).is_err());
        assert!(DecodedImage::new(0, 2, vec![]).is_err());
        assert!(DecodedImage::new(2, 2, vec![0; 16]).is_ok());
    }

    #[test]
    fn pixel_budget_rejects_huge_images() {
        // A header claiming 4096x4096 is fine; 8192x8192 is not.
        let err = check_budget(8192, 8192).unwrap_err();
        assert!(err.to_string().contains("too large"), "{err}");
        assert!(check_budget(2048, 2048).is_ok());
    }
}
