//! BMP / DIB decoding — in-tree, no external crate (KYVELIX-W115A).
//!
//! Covers what actually reaches a browser:
//!
//! * `BITMAPINFOHEADER` and the V2/V3/V4/V5 mask-carrying variants
//!   (40 / 52 / 56 / 64 / 108 / 124-byte headers),
//! * 1, 4, 8, 16, 24 and 32 bits per pixel,
//! * `BI_RGB`, `BI_BITFIELDS`, `BI_RLE8` and `BI_RLE4`,
//! * bottom-up and (negative height) top-down rows,
//! * palette lookups, including `biClrUsed`,
//! * the ICO/CUR DIB form: doubled height plus a 1-bit AND mask where a set
//!   bit means transparent.
//!
//! Output is straight RGBA8. 32-bit `BI_RGB` data (no alpha mask) decodes
//! opaque, matching how browsers treat such files; a declared alpha mask
//! switches the alpha channel on.

use super::decode::{check_budget, corrupt, DecodeError, DecodedImage};

const BI_RGB: u32 = 0;
const BI_RLE8: u32 = 1;
const BI_RLE4: u32 = 2;
const BI_BITFIELDS: u32 = 3;

fn rd_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn rd_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn rd_i32(b: &[u8], o: usize) -> i32 {
    rd_u32(b, o) as i32
}

/// Parsed DIB header plus the palette, ready for pixel extraction.
struct Dib {
    /// Stored width (always positive).
    width: u32,
    /// Stored height; negative means top-down. Doubled for ICO/CUR.
    height: i32,
    bit_count: u16,
    compression: u32,
    /// BGRA quads (the reserved byte is forced to opaque alpha).
    palette: Vec<[u8; 4]>,
    /// Channel masks: red, green, blue, alpha (0 = absent).
    masks: [u32; 4],
    /// Bytes of DIB header consumed.
    header_len: usize,
    /// Bytes between the header and the pixel array (palette, BI_BITFIELDS
    /// masks that live in the palette slot, …).
    palette_bytes: usize,
    /// ICO/CUR DIB: height is doubled and a 1-bit AND mask follows.
    ico: bool,
}

impl Dib {
    /// Row count actually holding pixels.
    fn rows(&self) -> Result<u32, DecodeError> {
        let h = self.height.unsigned_abs();
        if self.ico {
            if !h.is_multiple_of(2) {
                return Err(corrupt("BMP", "ICO DIB height is not even"));
            }
            Ok(h / 2)
        } else {
            Ok(h)
        }
    }

    fn top_down(&self) -> bool {
        self.height < 0
    }
}

/// Parse a DIB header (with palette) out of `dib`.
fn parse_dib(dib: &[u8], ico: bool) -> Result<Dib, DecodeError> {
    if dib.len() < 16 {
        return Err(corrupt("BMP", "truncated DIB header"));
    }
    let hsize = rd_u32(dib, 0) as usize;
    // 40 (INFO) / 52 (V2) / 56 (V3) / 64 (OS2v2) / 108 (V4) / 124 (V5).
    if !(hsize == 40 || hsize == 52 || hsize == 56 || hsize == 64 || hsize == 108 || hsize == 124) {
        return Err(corrupt(
            "BMP",
            format!("unsupported DIB header size {hsize}"),
        ));
    }
    if hsize > dib.len() {
        return Err(corrupt("BMP", "truncated DIB header"));
    }

    let width = rd_i32(dib, 4);
    let height = rd_i32(dib, 8);
    let bit_count = rd_u16(dib, 14);
    let compression = if hsize >= 40 { rd_u32(dib, 16) } else { BI_RGB };
    if width <= 0 {
        return Err(corrupt("BMP", "non-positive width"));
    }
    let width = width as u32;
    if !matches!(bit_count, 1 | 4 | 8 | 16 | 24 | 32) {
        return Err(corrupt("BMP", format!("unsupported bit depth {bit_count}")));
    }
    if !matches!(compression, BI_RGB | BI_RLE8 | BI_RLE4 | BI_BITFIELDS) {
        return Err(corrupt(
            "BMP",
            format!("unsupported compression {compression}"),
        ));
    }
    if compression == BI_RLE8 && bit_count != 8 {
        return Err(corrupt("BMP", "BI_RLE8 requires 8-bit pixels"));
    }
    if compression == BI_RLE4 && bit_count != 4 {
        return Err(corrupt("BMP", "BI_RLE4 requires 4-bit pixels"));
    }
    if compression == BI_BITFIELDS && bit_count <= 8 {
        return Err(corrupt("BMP", "bitfields on a palettised image"));
    }

    // ---- palette -------------------------------------------------------
    let clr_used = if hsize >= 40 {
        rd_u32(dib, 32) as usize
    } else {
        0
    };
    let max_entries = 1usize << bit_count;
    let entries = if bit_count <= 8 {
        if clr_used == 0 {
            max_entries
        } else {
            clr_used.min(max_entries)
        }
    } else {
        0
    };
    let mut palette_bytes = entries * 4;
    let mut palette = Vec::with_capacity(entries);
    for i in 0..entries {
        let o = hsize + i * 4;
        if o + 4 > dib.len() {
            return Err(corrupt("BMP", "truncated colour table"));
        }
        // The 4th byte of a BMP colour-table entry is reserved (always 0),
        // never alpha: palette entries are opaque.
        palette.push([dib[o + 2], dib[o + 1], dib[o], 255]);
    }

    // ---- channel masks -------------------------------------------------
    // Masks are held in R,G,B,A order (the order the BMP headers use), not
    // memory order: a 24-bit pixel is stored B,G,R but its red channel is
    // the one at bits 16..24.
    let mut masks = match bit_count {
        16 => [0x7C00, 0x03E0, 0x001F, 0],
        24 | 32 => [0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0],
        _ => [0, 0, 0, 0],
    };
    if compression == BI_BITFIELDS && hsize == 40 {
        // Masks sit in the palette slot, ahead of the colour table.
        let base = 40;
        if dib.len() < base + 12 {
            return Err(corrupt("BMP", "missing BI_BITFIELDS masks"));
        }
        masks[0] = rd_u32(dib, base);
        masks[1] = rd_u32(dib, base + 4);
        masks[2] = rd_u32(dib, base + 8);
        palette_bytes += 12;
        if dib.len() >= base + 16 {
            masks[3] = rd_u32(dib, base + 12);
            palette_bytes += 4;
        }
    } else if hsize >= 52 {
        masks[0] = rd_u32(dib, 40);
        masks[1] = rd_u32(dib, 44);
        masks[2] = rd_u32(dib, 48);
        if hsize >= 56 {
            masks[3] = rd_u32(dib, 52);
        }
    }

    Ok(Dib {
        width,
        height,
        bit_count,
        compression,
        palette,
        masks,
        header_len: hsize,
        palette_bytes,
        ico,
    })
}

/// Decode a complete `BM` file.
pub fn decode_bmp(data: &[u8]) -> Result<DecodedImage, DecodeError> {
    if data.len() < 26 {
        return Err(corrupt("BMP", "truncated file header"));
    }
    if &data[0..2] != b"BM" {
        return Err(corrupt("BMP", "bad signature"));
    }
    let offset = rd_u32(data, 10) as usize;
    let dib = &data[14..];
    let hint = offset.checked_sub(14);
    decode_dib_inner(dib, hint, false)
}

/// Decode a bare DIB, as stored inside an ICO/CUR entry.
pub fn decode_dib_ico(data: &[u8]) -> Result<DecodedImage, DecodeError> {
    decode_dib_inner(data, None, true)
}

fn decode_dib_inner(
    dib: &[u8],
    pixel_offset_hint: Option<usize>,
    ico: bool,
) -> Result<DecodedImage, DecodeError> {
    let hdr = parse_dib(dib, ico)?;
    let rows = hdr.rows()?;
    let width = hdr.width;
    check_budget(width, rows)?;

    // ---- locate the pixel array ----------------------------------------
    let computed = hdr.header_len + hdr.palette_bytes;
    let start = match pixel_offset_hint {
        Some(o) if o >= computed && o <= dib.len() => o,
        _ => computed,
    };
    if start > dib.len() {
        return Err(corrupt(
            "BMP",
            "pixel array starts past the end of the data",
        ));
    }
    let pixels = &dib[start..];

    let mut rgba = vec![0u8; width as usize * rows as usize * 4];

    match hdr.compression {
        BI_RLE8 | BI_RLE4 => {
            let indices = decode_rle(pixels, width, rows, hdr.compression)?;
            map_indices(&hdr, &indices, width, rows, &mut rgba)?;
        }
        _ => {
            decode_rows(&hdr, pixels, width, rows, &mut rgba)?;
        }
    }

    if ico {
        apply_and_mask(&hdr, pixels, width, rows, &mut rgba)?;
    }

    Ok(DecodedImage {
        width,
        height: rows,
        rgba,
    })
}

/// Row stride of the uncompressed pixel array, 4-byte aligned.
fn row_stride(width: u32, bit_count: u16) -> usize {
    (width as usize * bit_count as usize).div_ceil(32) * 4
}

/// Byte offset of stored row `r` (0 = first row in the file).
fn row_offset(hdr: &Dib, r: u32) -> usize {
    r as usize * row_stride(hdr.width, hdr.bit_count)
}

/// Output row index for stored row `r`.
fn out_row(hdr: &Dib, r: u32, rows: u32) -> usize {
    if hdr.top_down() {
        r as usize
    } else {
        (rows - 1 - r) as usize
    }
}

/// Extract one sample (palette index or packed channel value) at `x`.
fn sample_at(row: &[u8], x: usize, bit_count: u16) -> u32 {
    match bit_count {
        1 => (row[x / 8] >> (7 - (x % 8))) as u32 & 1,
        4 => {
            let b = row[x / 2];
            if x.is_multiple_of(2) {
                (b >> 4) as u32
            } else {
                (b & 0x0F) as u32
            }
        }
        8 => row[x] as u32,
        16 => u16::from_le_bytes([row[x * 2], row[x * 2 + 1]]) as u32,
        24 => u32::from_le_bytes([row[x * 3], row[x * 3 + 1], row[x * 3 + 2], 0]),
        32 => u32::from_le_bytes([row[x * 4], row[x * 4 + 1], row[x * 4 + 2], row[x * 4 + 3]]),
        _ => 0,
    }
}

/// Scale a masked channel value to 0..=255.
fn scale_channel(value: u32, bits: u32) -> u8 {
    if bits == 0 {
        return 0;
    }
    if bits >= 8 {
        return (value >> (bits - 8)) as u8;
    }
    ((value * 255 + bits / 2) / bits) as u8
}

fn decode_rows(
    hdr: &Dib,
    pixels: &[u8],
    width: u32,
    rows: u32,
    rgba: &mut [u8],
) -> Result<(), DecodeError> {
    let stride = row_stride(width, hdr.bit_count);
    let need = stride * rows as usize;
    if pixels.len() < need {
        return Err(corrupt(
            "BMP",
            format!("pixel array is {} bytes, expected {need}", pixels.len()),
        ));
    }
    let w = width as usize;
    for r in 0..rows {
        let row = &pixels[row_offset(hdr, r)..row_offset(hdr, r) + stride];
        let oy = out_row(hdr, r, rows);
        let dst = &mut rgba[oy * w * 4..oy * w * 4 + w * 4];
        for x in 0..w {
            let s = sample_at(row, x, hdr.bit_count);
            let d = &mut dst[x * 4..x * 4 + 4];
            if hdr.bit_count <= 8 {
                let idx = s as usize;
                if let Some(p) = hdr.palette.get(idx) {
                    d.copy_from_slice(p);
                } else {
                    d.copy_from_slice(&[0, 0, 0, 255]);
                }
            } else {
                let (rs, rc) = shift_of(hdr.masks[0]);
                let (gs, gc) = shift_of(hdr.masks[1]);
                let (bs, bc) = shift_of(hdr.masks[2]);
                let (as_, ac) = shift_of(hdr.masks[3]);
                d[0] = scale_channel((s & hdr.masks[0]) >> rs, rc);
                d[1] = scale_channel((s & hdr.masks[1]) >> gs, gc);
                d[2] = scale_channel((s & hdr.masks[2]) >> bs, bc);
                d[3] = if hdr.masks[3] != 0 {
                    scale_channel((s & hdr.masks[3]) >> as_, ac)
                } else if hdr.ico {
                    // ICO/CUR 32-bit XOR data has no alpha channel: the AND
                    // mask that follows decides, so keep the stored byte (0 in
                    // well-formed files) and let `apply_and_mask` fill it in.
                    (s >> 24) as u8
                } else {
                    255
                };
            }
        }
    }
    Ok(())
}

/// (shift, bit count) of a channel mask.
fn shift_of(mask: u32) -> (u32, u32) {
    if mask == 0 {
        return (0, 0);
    }
    let shift = mask.trailing_zeros();
    (shift, mask.count_ones())
}

/// Palette-map an index buffer (stored row order) into straight RGBA8.
fn map_indices(
    hdr: &Dib,
    indices: &[u8],
    width: u32,
    rows: u32,
    rgba: &mut [u8],
) -> Result<(), DecodeError> {
    let w = width as usize;
    for r in 0..rows as usize {
        let oy = out_row(hdr, r as u32, rows);
        let src = &indices[r * w..r * w + w];
        let dst = &mut rgba[oy * w * 4..oy * w * 4 + w * 4];
        for x in 0..w {
            let idx = src[x] as usize;
            if let Some(p) = hdr.palette.get(idx) {
                dst[x * 4..x * 4 + 4].copy_from_slice(p);
            } else {
                dst[x * 4..x * 4 + 4].copy_from_slice(&[0, 0, 0, 255]);
            }
        }
    }
    Ok(())
}

/// Decode `BI_RLE8` / `BI_RLE4` into an index buffer in stored row order.
fn decode_rle(
    pixels: &[u8],
    width: u32,
    rows: u32,
    compression: u32,
) -> Result<Vec<u8>, DecodeError> {
    let w = width as usize;
    let h = rows as usize;
    let mut out = vec![0u8; w * h];
    let mut x = 0usize;
    let mut y = 0usize;
    let mut i = 0usize;
    while i + 1 < pixels.len() && y < h {
        let count = pixels[i];
        let value = pixels[i + 1];
        i += 2;
        if count != 0 {
            // Encoded run.
            let n = count as usize;
            match compression {
                BI_RLE8 => {
                    for k in 0..n {
                        if x + k >= w {
                            break;
                        }
                        out[y * w + x + k] = value;
                    }
                }
                _ => {
                    // BI_RLE4: two indices per byte, high nibble first.
                    let hi = value >> 4;
                    let lo = value & 0x0F;
                    for k in 0..n {
                        if x + k >= w {
                            break;
                        }
                        out[y * w + x + k] = if k % 2 == 0 { hi } else { lo };
                    }
                }
            }
            x += n;
            continue;
        }
        match value {
            0 => {
                // End of line.
                x = 0;
                y += 1;
            }
            1 => break, // End of bitmap.
            2 => {
                // Delta.
                if i + 1 >= pixels.len() {
                    return Err(corrupt("BMP", "truncated RLE delta"));
                }
                x += pixels[i] as usize;
                y += pixels[i + 1] as usize;
                i += 2;
                if x >= w || y >= h {
                    return Err(corrupt("BMP", "RLE delta outside the image"));
                }
            }
            n => {
                // Absolute run of `n` units.
                let units = n as usize;
                match compression {
                    BI_RLE8 => {
                        if i + units > pixels.len() {
                            return Err(corrupt("BMP", "truncated RLE absolute run"));
                        }
                        for k in 0..units {
                            if x + k >= w {
                                break;
                            }
                            out[y * w + x + k] = pixels[i + k];
                        }
                        i += units;
                    }
                    _ => {
                        let bytes = units.div_ceil(2);
                        if i + bytes > pixels.len() {
                            return Err(corrupt("BMP", "truncated RLE absolute run"));
                        }
                        for k in 0..units {
                            if x + k >= w {
                                break;
                            }
                            let b = pixels[i + k / 2];
                            out[y * w + x + k] = if k % 2 == 0 { b >> 4 } else { b & 0x0F };
                        }
                        i += bytes;
                        // Absolute runs are padded to a 2-byte boundary.
                        if bytes % 2 == 1 {
                            i += 1;
                        }
                    }
                }
                x += units;
            }
        }
    }
    Ok(out)
}

/// Apply the ICO/CUR 1-bit AND mask (set bit = transparent) that follows the
/// pixel array. Only used when the XOR data carries no alpha of its own.
fn apply_and_mask(
    hdr: &Dib,
    pixels: &[u8],
    width: u32,
    rows: u32,
    rgba: &mut [u8],
) -> Result<(), DecodeError> {
    let stride = row_stride(width, hdr.bit_count);
    let xor_bytes = stride * rows as usize;
    let w = width as usize;
    let h = rows as usize;

    // 32-bit icons carry alpha in the XOR data; only fall back to the AND
    // mask when that alpha is entirely zero (a common authoring bug).
    if hdr.bit_count == 32 {
        let opaque = rgba.iter().skip(3).step_by(4).any(|&a| a != 0);
        if opaque {
            return Ok(());
        }
    }

    let and_stride = w.div_ceil(32) * 4;
    let base = xor_bytes;
    if base + and_stride * h > pixels.len() {
        return Err(corrupt("ICO", "truncated AND mask"));
    }
    for r in 0..h {
        let oy = if hdr.top_down() { r } else { h - 1 - r };
        let mask_row = &pixels[base + r * and_stride..base + r * and_stride + and_stride];
        for x in 0..w {
            let transparent = (mask_row[x / 8] >> (7 - (x % 8))) & 1 != 0;
            rgba[(oy * w + x) * 4 + 3] = if transparent { 0 } else { 255 };
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::vectors;

    #[test]
    fn bmp_24_bit_bottom_up() {
        let img = decode_bmp(vectors::BMP_2X2_24).expect("decode");
        assert_eq!((img.width, img.height), (2, 2));
        // Bottom-up rows: file row 0 is the image's bottom row.
        assert_eq!(&img.rgba[0..4], &[255, 0, 0, 255]); // (0,0) red
        assert_eq!(&img.rgba[4..8], &[0, 255, 0, 255]); // (1,0) green
        assert_eq!(&img.rgba[8..12], &[0, 0, 255, 255]); // (0,1) blue
        assert_eq!(&img.rgba[12..16], &[255, 255, 255, 255]); // (1,1) white
    }

    #[test]
    fn bmp_32_bit_top_down_is_opaque_without_mask() {
        let img = decode_bmp(vectors::BMP_2X2_32_TOPDOWN).expect("decode");
        assert_eq!((img.width, img.height), (2, 2));
        assert_eq!(&img.rgba[0..4], &[255, 0, 0, 255]);
        assert_eq!(&img.rgba[4..8], &[0, 255, 0, 255]);
        assert_eq!(&img.rgba[8..12], &[0, 0, 255, 255]);
        assert_eq!(&img.rgba[12..16], &[255, 255, 255, 255]);
    }

    #[test]
    fn bmp_32_bit_v4_alpha_mask() {
        let img = decode_bmp(vectors::BMP_2X2_32_V4ALPHA).expect("decode");
        assert_eq!(&img.rgba[0..4], &[255, 0, 0, 255]);
        assert_eq!(&img.rgba[4..8], &[0, 255, 0, 128]);
        assert_eq!(&img.rgba[8..12], &[0, 0, 255, 64]);
        assert_eq!(&img.rgba[12..16], &[255, 255, 255, 255]);
    }

    #[test]
    fn bmp_8_bit_palette() {
        let img = decode_bmp(vectors::BMP_2X2_8PAL).expect("decode");
        assert_eq!(&img.rgba[0..4], &[255, 0, 0, 255]);
        assert_eq!(&img.rgba[4..8], &[0, 255, 0, 255]);
        assert_eq!(&img.rgba[8..12], &[0, 0, 255, 255]);
        assert_eq!(&img.rgba[12..16], &[255, 255, 255, 255]);
    }

    #[test]
    fn bmp_rejects_garbage() {
        assert!(decode_bmp(b"BM not really a bitmap at all, no").is_err());
        assert!(decode_bmp(&[0u8; 8]).is_err());
    }
}
