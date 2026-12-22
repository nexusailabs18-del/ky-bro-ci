//! Image header parsing for intrinsic dimensions (width, height).
//! Parses minimal headers without full decode. Supports PNG, JPEG, GIF, WebP, BMP, ICO.
//!
//! Real pixel decode lives in the [`decode`] submodule (KYVELIX-W115A):
//! [`decode`] turns encoded bytes into straight RGBA8 for `<img>` /
//! `drawImage` / texture upload. GIF and BMP are decoded in-tree
//! ([`gif`], [`bmp`]); PNG uses the workspace-locked `png` crate, JPEG
//! uses `jpeg-decoder` and WebP uses `image-webp` (all pure Rust, see
//! `Cargo.toml`).

mod bmp;
pub mod decode;
mod gif;
pub(crate) mod vectors;
mod webp;

pub use decode::{decode, DecodeError, DecodedImage, ImageFormat};

use std::io::{Cursor, Read};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ImageDimError {
    #[error("insufficient data for {format} header")]
    InsufficientData { format: &'static str },
    #[error("invalid {format} signature")]
    InvalidSignature { format: &'static str },
    #[error("unsupported {format} variant: {detail}")]
    UnsupportedVariant {
        format: &'static str,
        detail: String,
    },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageDims {
    pub width: u32,
    pub height: u32,
}

impl ImageDims {
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }
}

/// Parse image dimensions from raw bytes. Returns (width, height) or error.
/// Only reads the minimal header bytes needed for each format.
pub fn dims_from_bytes(data: &[u8]) -> Result<ImageDims, ImageDimError> {
    if data.len() < 12 {
        return Err(ImageDimError::InsufficientData { format: "unknown" });
    }

    // PNG: 89 50 4E 47 0D 0A 1A 0A
    if data.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        return parse_png(data);
    }

    // JPEG: FF D8 FF
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return parse_jpeg(data);
    }

    // GIF: "GIF87a" or "GIF89a"
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return parse_gif(data);
    }

    // WebP: "RIFF" .... "WEBP"
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return parse_webp(data);
    }

    // BMP: "BM"
    if data.starts_with(b"BM") {
        return parse_bmp(data);
    }

    // ICO: 00 00 01 00
    if data.len() >= 4 && data[0] == 0x00 && data[1] == 0x00 && data[2] == 0x01 && data[3] == 0x00 {
        return parse_ico(data);
    }

    Err(ImageDimError::InvalidSignature { format: "unknown" })
}

/// Parse PNG dimensions from IHDR chunk.
/// PNG signature (8 bytes) + IHDR chunk: length (4) + "IHDR" (4) + width (4) + height (4) + ...
fn parse_png(data: &[u8]) -> Result<ImageDims, ImageDimError> {
    if data.len() < 8 + 4 + 4 + 4 + 4 {
        return Err(ImageDimError::InsufficientData { format: "PNG" });
    }
    // Skip signature (8), chunk length (4), chunk type "IHDR" (4)
    let width = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
    let height = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
    if width == 0 || height == 0 {
        return Err(ImageDimError::UnsupportedVariant {
            format: "PNG",
            detail: "zero dimension".into(),
        });
    }
    Ok(ImageDims::new(width, height))
}

/// Parse JPEG dimensions from SOF markers (SOF0, SOF1, SOF2, SOF3, SOF5, SOF6, SOF7, SOF9, SOF10, SOF11, SOF13, SOF14, SOF15).
fn parse_jpeg(data: &[u8]) -> Result<ImageDims, ImageDimError> {
    let mut cursor = Cursor::new(data);
    // Skip SOI marker (FF D8)
    cursor.read_exact(&mut [0u8; 2])?;

    loop {
        let mut marker = [0u8; 2];
        if cursor.read_exact(&mut marker).is_err() {
            break;
        }
        if marker[0] != 0xFF {
            continue; // Not a marker, skip
        }
        let marker_type = marker[1];

        // Standalone markers (no length): RST0-RST7 (FF D0-D7), SOI (FF D8), EOI (FF D9), TEM (FF 01)
        if (0xD0..=0xD7).contains(&marker_type)
            || marker_type == 0xD8
            || marker_type == 0xD9
            || marker_type == 0x01
        {
            continue;
        }

        // Read segment length (2 bytes, big-endian, includes the 2 bytes of length itself)
        let mut len_bytes = [0u8; 2];
        cursor.read_exact(&mut len_bytes)?;
        let seg_len = u16::from_be_bytes(len_bytes) as usize;
        if seg_len < 2 {
            return Err(ImageDimError::UnsupportedVariant {
                format: "JPEG",
                detail: "invalid segment length".into(),
            });
        }

        // SOF markers that contain dimensions: C0, C1, C2, C3, C5, C6, C7, C9, CA, CB, CD, CE, CF
        const SOF_MARKERS: &[u8] = &[
            0xC0, 0xC1, 0xC2, 0xC3, 0xC5, 0xC6, 0xC7, 0xC9, 0xCA, 0xCB, 0xCD, 0xCE, 0xCF,
        ];
        if SOF_MARKERS.contains(&marker_type) {
            // SOF segment: precision (1) + height (2) + width (2) + components (1) + ...
            if seg_len < 8 {
                return Err(ImageDimError::InsufficientData { format: "JPEG" });
            }
            let mut sof_data = vec![0u8; seg_len - 2];
            cursor.read_exact(&mut sof_data)?;
            let height = u16::from_be_bytes([sof_data[1], sof_data[2]]) as u32;
            let width = u16::from_be_bytes([sof_data[3], sof_data[4]]) as u32;
            if width == 0 || height == 0 {
                return Err(ImageDimError::UnsupportedVariant {
                    format: "JPEG",
                    detail: "zero dimension".into(),
                });
            }
            return Ok(ImageDims::new(width, height));
        } else {
            // Skip segment data
            let skip = seg_len - 2;
            let mut buf = vec![0u8; skip.min(4096)];
            let mut remaining = skip;
            while remaining > 0 {
                let to_read = remaining.min(buf.len());
                cursor.read_exact(&mut buf[..to_read])?;
                remaining -= to_read;
            }
        }
    }

    Err(ImageDimError::UnsupportedVariant {
        format: "JPEG",
        detail: "no SOF marker found".into(),
    })
}

/// Parse GIF dimensions from Logical Screen Descriptor.
/// GIF signature (6) + Logical Screen Descriptor (7): width (2) + height (2) + ...
fn parse_gif(data: &[u8]) -> Result<ImageDims, ImageDimError> {
    if data.len() < 6 + 7 {
        return Err(ImageDimError::InsufficientData { format: "GIF" });
    }
    // Skip signature (6)
    let width = u16::from_le_bytes([data[6], data[7]]) as u32;
    let height = u16::from_le_bytes([data[8], data[9]]) as u32;
    if width == 0 || height == 0 {
        return Err(ImageDimError::UnsupportedVariant {
            format: "GIF",
            detail: "zero dimension".into(),
        });
    }
    Ok(ImageDims::new(width, height))
}

/// Parse WebP dimensions from VP8/VP8L/VP8X chunks.
/// RIFF header (12) + chunk(s). VP8/VP8L: 10/14 bytes after chunk header. VP8X: 10 bytes.
fn parse_webp(data: &[u8]) -> Result<ImageDims, ImageDimError> {
    if data.len() < 12 {
        return Err(ImageDimError::InsufficientData { format: "WebP" });
    }
    // RIFF header: "RIFF" (4) + file_size (4) + "WEBP" (4)
    let mut cursor = Cursor::new(&data[12..]);

    loop {
        let mut chunk_header = [0u8; 8];
        if cursor.read_exact(&mut chunk_header).is_err() {
            break;
        }
        let chunk_tag = &chunk_header[0..4];
        let chunk_size = u32::from_le_bytes([
            chunk_header[4],
            chunk_header[5],
            chunk_header[6],
            chunk_header[7],
        ]) as usize;

        // VP8 chunk (lossy)
        if chunk_tag == b"VP8 " {
            if chunk_size < 10 {
                return Err(ImageDimError::InsufficientData { format: "WebP" });
            }
            let mut vp8_data = vec![0u8; chunk_size.min(10)];
            cursor.read_exact(&mut vp8_data)?;
            // VP8 payload: frame tag (3) | start code 9D 01 2A (3) |
            //             horizontal size code (2) | vertical size code (2).
            // Each size code is a 14-bit (size - 1) plus a 2-bit scale factor.
            if vp8_data[3..6] != [0x9D, 0x01, 0x2A] {
                return Err(ImageDimError::InvalidSignature { format: "WebP/VP8" });
            }
            let width = u16::from_le_bytes([vp8_data[6], vp8_data[7]]) as u32 & 0x3FFF;
            let height = u16::from_le_bytes([vp8_data[8], vp8_data[9]]) as u32 & 0x3FFF;
            if width == 0 || height == 0 {
                return Err(ImageDimError::UnsupportedVariant {
                    format: "WebP/VP8",
                    detail: "zero dimension".into(),
                });
            }
            return Ok(ImageDims::new(width, height));
        }

        // VP8L chunk (lossless)
        if chunk_tag == b"VP8L" {
            if chunk_size < 5 {
                return Err(ImageDimError::InsufficientData { format: "WebP" });
            }
            let mut vp8l_data = vec![0u8; chunk_size.min(5)];
            cursor.read_exact(&mut vp8l_data)?;
            // VP8L payload: signature 0x2F (1) then one 32-bit little-endian word
            // holding width-1 (14 bits) | height-1 (14 bits) | alpha (1) | version (3).
            if vp8l_data[0] != 0x2F {
                return Err(ImageDimError::InvalidSignature {
                    format: "WebP/VP8L",
                });
            }
            let bits = u32::from_le_bytes([vp8l_data[1], vp8l_data[2], vp8l_data[3], vp8l_data[4]]);
            let width = (bits & 0x3FFF) + 1;
            let height = ((bits >> 14) & 0x3FFF) + 1;
            if width == 0 || height == 0 {
                return Err(ImageDimError::UnsupportedVariant {
                    format: "WebP/VP8L",
                    detail: "zero dimension".into(),
                });
            }
            return Ok(ImageDims::new(width, height));
        }

        // VP8X chunk (extended)
        if chunk_tag == b"VP8X" {
            if chunk_size < 10 {
                return Err(ImageDimError::InsufficientData { format: "WebP" });
            }
            let mut vp8x_data = vec![0u8; chunk_size.min(10)];
            cursor.read_exact(&mut vp8x_data)?;
            // VP8X: flags (4) + width (3 bytes, 24 bits) + height (3 bytes, 24 bits)
            // width/height are (value + 1)
            let width = ((vp8x_data[4] as u32)
                | ((vp8x_data[5] as u32) << 8)
                | ((vp8x_data[6] as u32) << 16))
                + 1;
            let height = ((vp8x_data[7] as u32)
                | ((vp8x_data[8] as u32) << 8)
                | ((vp8x_data[9] as u32) << 16))
                + 1;
            if width == 0 || height == 0 {
                return Err(ImageDimError::UnsupportedVariant {
                    format: "WebP/VP8X",
                    detail: "zero dimension".into(),
                });
            }
            return Ok(ImageDims::new(width, height));
        }

        // Skip other chunks (chunk size is padded to even)
        let padded_size = (chunk_size + 1) & !1;
        let mut skip_buf = vec![0u8; padded_size.min(4096)];
        let mut remaining = padded_size;
        while remaining > 0 {
            let to_read = remaining.min(skip_buf.len());
            cursor.read_exact(&mut skip_buf[..to_read])?;
            remaining -= to_read;
        }
    }

    Err(ImageDimError::UnsupportedVariant {
        format: "WebP",
        detail: "no VP8/VP8L/VP8X chunk found".into(),
    })
}

/// Parse BMP dimensions from BITMAPINFOHEADER / BITMAPV4HEADER / BITMAPV5HEADER.
/// BMP signature "BM" (2) + file header (12) + DIB header (variable).
fn parse_bmp(data: &[u8]) -> Result<ImageDims, ImageDimError> {
    if data.len() < 2 + 12 + 4 {
        return Err(ImageDimError::InsufficientData { format: "BMP" });
    }
    // Skip "BM" (2) + file header (12) = 14 bytes
    // DIB header starts at offset 14, first 4 bytes = header size
    let dib_header_size = u32::from_le_bytes([data[14], data[15], data[16], data[17]]) as usize;
    if data.len() < 14 + dib_header_size {
        return Err(ImageDimError::InsufficientData { format: "BMP" });
    }
    // BITMAPINFOHEADER (40), BITMAPV4HEADER (108), BITMAPV5HEADER (124) all have width/height at offset 4/8
    if dib_header_size < 16 {
        return Err(ImageDimError::UnsupportedVariant {
            format: "BMP",
            detail: "DIB header too small".into(),
        });
    }
    let width = i32::from_le_bytes([data[18], data[19], data[20], data[21]]);
    let height = i32::from_le_bytes([data[22], data[23], data[24], data[25]]);
    // Height can be negative (top-down DIB), take absolute value
    let width = width.unsigned_abs();
    let height = height.unsigned_abs();
    if width == 0 || height == 0 {
        return Err(ImageDimError::UnsupportedVariant {
            format: "BMP",
            detail: "zero dimension".into(),
        });
    }
    Ok(ImageDims::new(width, height))
}

/// Parse ICO dimensions. ICO contains multiple images; return the largest.
/// ICO header: 00 00 01 00 (4) + count (2) + entries (16 each).
/// Each entry: width (1, 0=256), height (1, 0=256), color_count (1), reserved (1), planes (2), bit_count (2), image_size (4), image_offset (4).
/// Image data at offset is either BMP (without file header) or PNG.
fn parse_ico(data: &[u8]) -> Result<ImageDims, ImageDimError> {
    if data.len() < 6 {
        return Err(ImageDimError::InsufficientData { format: "ICO" });
    }
    let count = u16::from_le_bytes([data[4], data[5]]) as usize;
    if data.len() < 6 + count * 16 {
        return Err(ImageDimError::InsufficientData { format: "ICO" });
    }

    let mut best: Option<ImageDims> = None;

    for i in 0..count {
        let entry_off = 6 + i * 16;
        let w = data[entry_off] as u32;
        let h = data[entry_off + 1] as u32;
        let width = if w == 0 { 256 } else { w };
        let height = if h == 0 { 256 } else { h };
        let image_size = u32::from_le_bytes([
            data[entry_off + 8],
            data[entry_off + 9],
            data[entry_off + 10],
            data[entry_off + 11],
        ]) as usize;
        let image_offset = u32::from_le_bytes([
            data[entry_off + 12],
            data[entry_off + 13],
            data[entry_off + 14],
            data[entry_off + 15],
        ]) as usize;

        if image_offset + image_size > data.len() {
            continue;
        }
        let image_data = &data[image_offset..image_offset + image_size];

        // Try PNG first (ICO can embed PNG)
        let dims = if image_data.len() >= 8
            && image_data.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A])
        {
            parse_png(image_data).ok()
        } else {
            // Otherwise assume BMP (without file header)
            parse_bmp_ico(image_data).ok()
        };

        if let Some(d) = dims {
            if d.width == width && d.height == height {
                // Prefer exact match from directory entry
                best = Some(d);
                break;
            }
            best = best.map_or(Some(d), |b| {
                Some(if d.width * d.height > b.width * b.height {
                    d
                } else {
                    b
                })
            });
        } else {
            // Fallback to directory entry
            let d = ImageDims::new(width, height);
            best = best.map_or(Some(d), |b| {
                Some(if d.width * d.height > b.width * b.height {
                    d
                } else {
                    b
                })
            });
        }
    }

    best.ok_or(ImageDimError::UnsupportedVariant {
        format: "ICO",
        detail: "no valid image entries".into(),
    })
}

/// Parse BMP dimensions from ICO-embedded BMP (no file header, starts with DIB header).
fn parse_bmp_ico(data: &[u8]) -> Result<ImageDims, ImageDimError> {
    if data.len() < 4 {
        return Err(ImageDimError::InsufficientData { format: "BMP/ICO" });
    }
    let dib_header_size = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if data.len() < dib_header_size {
        return Err(ImageDimError::InsufficientData { format: "BMP/ICO" });
    }
    if dib_header_size < 16 {
        return Err(ImageDimError::UnsupportedVariant {
            format: "BMP/ICO",
            detail: "DIB header too small".into(),
        });
    }
    let width = i32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let height = i32::from_le_bytes([data[8], data[9], data[10], data[11]]);
    // ICO BMP height is doubled (includes AND mask), take half
    let width = width.unsigned_abs();
    let height = height.unsigned_abs().div_ceil(2);
    if width == 0 || height == 0 {
        return Err(ImageDimError::UnsupportedVariant {
            format: "BMP/ICO",
            detail: "zero dimension".into(),
        });
    }
    Ok(ImageDims::new(width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Minimal valid PNG (1x1 transparent)
    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, // signature
        0x00, 0x00, 0x00, 0x0D, // IHDR length (13)
        0x49, 0x48, 0x44, 0x52, // "IHDR"
        0x00, 0x00, 0x00, 0x01, // width: 1
        0x00, 0x00, 0x00, 0x01, // height: 1
        0x08, 0x06, 0x00, 0x00, 0x00, // bit depth, color type, compression, filter, interlace
        0x1F, 0x15, 0xC4, 0x89, // CRC
        // IDAT (minimal)
        0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0x0F, 0x00, 0x01,
        0x01, 0x00, 0x05, 0x00, 0x1A, 0x0C, 0x02, 0xD7, 0x9C, // IEND
        0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    // Minimal JPEG (1x1) - SOF0 baseline DCT
    const JPEG_1X1: &[u8] = &[
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x01, 0x00,
        0x48, 0x00, 0x48, 0x00, 0x00, // APP0
        0xFF, 0xDB, 0x00, 0x43, 0x00, 0x08, 0x06, 0x06, 0x07, 0x06, 0x05, 0x08, 0x07, 0x07, 0x07,
        0x09, 0x09, 0x08, 0x0A, 0x0C, 0x14, 0x0D, 0x0C, 0x0B, 0x0B, 0x0C, 0x19, 0x12, 0x13, 0x0F,
        0x14, 0x1D, 0x1A, 0x1F, 0x1E, 0x1D, 0x1A, 0x1C, 0x1C, 0x20, 0x24, 0x2E, 0x27, 0x20, 0x22,
        0x2C, 0x23, 0x1C, 0x1C, 0x28, 0x37, 0x29, 0x2C, 0x30, 0x31, 0x34, 0x34, 0x34, 0x1F, 0x27,
        0x39, 0x3D, 0x38, 0x32, 0x3C, 0x2E, 0x33, 0x34, 0x32, // DQT
        0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11, 0x00, 0x02, 0x11,
        0x01, 0x03, 0x11, 0x01, // SOF0: 1x1
        0xFF, 0xC4, 0x00, 0x1F, 0x00, 0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08,
        0x09, 0x0A, 0x0B, // DHT
        0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, // SOS
        0xFF, 0xD9, // EOI
    ];

    // Minimal GIF (1x1)
    const GIF_1X1: &[u8] = &[
        0x47, 0x49, 0x46, 0x38, 0x39, 0x61, // "GIF89a"
        0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, // Logical Screen Descriptor: 1x1
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // Global color table (none)
        0x21, 0xF9, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00, // Graphic Control Extension
        0x2C, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44, 0x01,
        0x00, // Image Descriptor
        0x3B, // Trailer
    ];

    // Minimal WebP VP8 (1x1)
    const WEBP_VP8_1X1: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, // "RIFF"
        0x2E, 0x00, 0x00, 0x00, // file size (46)
        0x57, 0x45, 0x42, 0x50, // "WEBP"
        0x56, 0x50, 0x38, 0x20, // "VP8 "
        0x1A, 0x00, 0x00, 0x00, // chunk size (26)
        0x00, 0x00, 0x00, // frame tag (keyframe, no features)
        0x9D, 0x01, 0x2A, // start code
        0x01, 0x00, // horizontal size code: 1
        0x01, 0x00, // vertical size code: 1
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, // dummy frame data
    ];

    // Minimal WebP VP8L (1x1)
    const WEBP_VP8L_1X1: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, // "RIFF"
        0x2A, 0x00, 0x00, 0x00, // file size
        0x57, 0x45, 0x42, 0x50, // "WEBP"
        0x56, 0x50, 0x38, 0x4C, // "VP8L"
        0x16, 0x00, 0x00, 0x00, // chunk size (22)
        0x2F, // VP8L signature
        0x00, 0x00, 0x00, 0x00, // width-1 = 0, height-1 = 0, no alpha, version 0
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // dummy data
    ];

    // Minimal WebP VP8X (1x1)
    const WEBP_VP8X_1X1: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, // "RIFF"
        0x32, 0x00, 0x00, 0x00, // file size
        0x57, 0x45, 0x42, 0x50, // "WEBP"
        0x56, 0x50, 0x38, 0x58, // "VP8X"
        0x0A, 0x00, 0x00, 0x00, // chunk size (10)
        0x00, 0x00, 0x00, 0x00, // flags
        0x00, 0x00, 0x00, // width - 1 = 0
        0x00, 0x00, 0x00, // height - 1 = 0
    ];

    // Minimal BMP (1x1, 24-bit)
    const BMP_1X1: &[u8] = &[
        0x42, 0x4D, // "BM"
        0x3E, 0x00, 0x00, 0x00, // file size (62)
        0x00, 0x00, 0x00, 0x00, // reserved
        0x3E, 0x00, 0x00, 0x00, // data offset (62)
        0x28, 0x00, 0x00, 0x00, // DIB header size (40)
        0x01, 0x00, 0x00, 0x00, // width: 1
        0x01, 0x00, 0x00, 0x00, // height: 1
        0x01, 0x00, // planes: 1
        0x18, 0x00, // bit count: 24
        0x00, 0x00, 0x00, 0x00, // compression: 0 (BI_RGB)
        0x04, 0x00, 0x00, 0x00, // image size: 4 (padded row)
        0x00, 0x00, 0x00, 0x00, // x pixels per meter
        0x00, 0x00, 0x00, 0x00, // y pixels per meter
        0x00, 0x00, 0x00, 0x00, // colors used
        0x00, 0x00, 0x00, 0x00, // colors important
        0x00, 0x00, 0x00, 0x00, // pixel data (padded)
    ];

    // Minimal ICO with one 1x1 BMP entry
    const ICO_1X1: &[u8] = &[
        0x00, 0x00, 0x01, 0x00, // ICO header: reserved(2)=0, type(2)=1 (icon), count(2)=1
        0x01, 0x00, // count = 1
        // Entry 1
        0x01, 0x01, 0x00, 0x00, 0x01, 0x00, 0x18,
        0x00, // width=1, height=1, colors=0, reserved=0, planes=1, bit_count=24
        0x28, 0x00, 0x00, 0x00, // image size (40)
        0x16, 0x00, 0x00, 0x00, // image offset (22)
        // BMP data (no file header, starts with DIB header)
        0x28, 0x00, 0x00, 0x00, // DIB header size (40)
        0x01, 0x00, 0x00, 0x00, // width: 1
        0x02, 0x00, 0x00, 0x00, // height: 2 (doubled for AND mask)
        0x01, 0x00, // planes: 1
        0x18, 0x00, // bit count: 24
        0x00, 0x00, 0x00, 0x00, // compression: 0
        0x04, 0x00, 0x00, 0x00, // image size
        0x00, 0x00, 0x00, 0x00, // x ppm
        0x00, 0x00, 0x00, 0x00, // y ppm
        0x00, 0x00, 0x00, 0x00, // colors used
        0x00, 0x00, 0x00, 0x00, // colors important
        0x00, 0x00, 0x00, 0x00, // pixel data
    ];

    #[test]
    fn test_png_dims() {
        let dims = dims_from_bytes(PNG_1X1).unwrap();
        assert_eq!(dims.width, 1);
        assert_eq!(dims.height, 1);
    }

    #[test]
    fn test_jpeg_dims() {
        let dims = dims_from_bytes(JPEG_1X1).unwrap();
        assert_eq!(dims.width, 1);
        assert_eq!(dims.height, 1);
    }

    #[test]
    fn test_gif_dims() {
        let dims = dims_from_bytes(GIF_1X1).unwrap();
        assert_eq!(dims.width, 1);
        assert_eq!(dims.height, 1);
    }

    #[test]
    fn test_webp_vp8_dims() {
        let dims = dims_from_bytes(WEBP_VP8_1X1).unwrap();
        assert_eq!(dims.width, 1);
        assert_eq!(dims.height, 1);
    }

    #[test]
    fn test_webp_vp8l_dims() {
        let dims = dims_from_bytes(WEBP_VP8L_1X1).unwrap();
        assert_eq!(dims.width, 1);
        assert_eq!(dims.height, 1);
    }

    #[test]
    fn test_webp_vp8x_dims() {
        let dims = dims_from_bytes(WEBP_VP8X_1X1).unwrap();
        assert_eq!(dims.width, 1);
        assert_eq!(dims.height, 1);
    }

    #[test]
    fn test_bmp_dims() {
        let dims = dims_from_bytes(BMP_1X1).unwrap();
        assert_eq!(dims.width, 1);
        assert_eq!(dims.height, 1);
    }

    #[test]
    fn test_ico_dims() {
        let dims = dims_from_bytes(ICO_1X1).unwrap();
        assert_eq!(dims.width, 1);
        assert_eq!(dims.height, 1);
    }

    #[test]
    fn test_larger_dims() {
        // PNG 100x200
        let mut png = PNG_1X1.to_vec();
        png[16..20].copy_from_slice(&100u32.to_be_bytes());
        png[20..24].copy_from_slice(&200u32.to_be_bytes());
        let dims = dims_from_bytes(&png).unwrap();
        assert_eq!(dims.width, 100);
        assert_eq!(dims.height, 200);

        // JPEG 300x400
        let mut jpeg = JPEG_1X1.to_vec();
        // SOF0 segment at offset after APP0 and DQT
        // Find SOF0 marker (FF C0)
        let sof_pos = jpeg.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
        // SOF structure: marker(2) + length(2) + precision(1) + height(2) + width(2) + ...
        jpeg[sof_pos + 2] = 0x00; // length high
        jpeg[sof_pos + 3] = 0x0B; // length low (11)
        jpeg[sof_pos + 4] = 0x08; // precision
        jpeg[sof_pos + 5] = 0x01; // height high
        jpeg[sof_pos + 6] = 0x2C; // height low (300)
        jpeg[sof_pos + 7] = 0x01; // width high
        jpeg[sof_pos + 8] = 0x90; // width low (400)
        let dims = dims_from_bytes(&jpeg).unwrap();
        assert_eq!(dims.width, 400);
        assert_eq!(dims.height, 300);
    }
}
