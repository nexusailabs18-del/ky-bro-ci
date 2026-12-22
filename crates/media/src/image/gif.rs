//! GIF decoding — in-tree LZW, no external crate (KYVELIX-W115A).
//!
//! Decodes the **first frame** of a GIF87a/GIF89a stream into straight RGBA8:
//! global or local colour tables, the Graphic Control Extension's
//! transparency flag/index, 4-pass interlacing, and sub-rectangle frames
//! (the frame is blitted onto a transparent logical screen, matching how a
//! browser composites the first frame of an animated GIF).
//!
//! Later frames, animation timing and disposal methods are out of scope:
//! `<img>` / `drawImage` only ever need the first frame's pixels.

use super::decode::{check_budget, corrupt, DecodeError, DecodedImage};

/// Decode the first frame of a GIF into straight RGBA8.
pub fn decode_gif(data: &[u8]) -> Result<DecodedImage, DecodeError> {
    if data.len() < 13 {
        return Err(corrupt("GIF", "truncated header"));
    }
    if !data.starts_with(b"GIF87a") && !data.starts_with(b"GIF89a") {
        return Err(corrupt("GIF", "bad signature"));
    }
    let screen_w = u16::from_le_bytes([data[6], data[7]]) as u32;
    let screen_h = u16::from_le_bytes([data[8], data[9]]) as u32;
    let flags = data[10];
    if screen_w == 0 || screen_h == 0 {
        return Err(corrupt("GIF", "zero logical screen"));
    }
    check_budget(screen_w, screen_h)?;

    let mut pos = 13usize;
    let mut global: Vec<[u8; 4]> = Vec::new();
    if flags & 0x80 != 0 {
        let n = 2usize << (flags & 0x07);
        if pos + n * 3 > data.len() {
            return Err(corrupt("GIF", "truncated global colour table"));
        }
        global.reserve(n);
        for i in 0..n {
            let o = pos + i * 3;
            global.push([data[o], data[o + 1], data[o + 2], 255]);
        }
        pos += n * 3;
    }

    // First-frame state.
    let mut transparent: Option<u8> = None;
    let mut frame: Option<DecodedImage> = None;

    while pos < data.len() {
        match data[pos] {
            0x3B => break, // trailer
            0x21 => {
                // Extension.
                pos += 1;
                if pos >= data.len() {
                    return Err(corrupt("GIF", "truncated extension"));
                }
                let label = data[pos];
                pos += 1;
                if label == 0xF9 {
                    // Graphic Control Extension.
                    let block = read_sub_blocks(data, &mut pos)?;
                    if block.len() >= 4 {
                        let gce_flags = block[0];
                        if gce_flags & 0x01 != 0 {
                            transparent = Some(block[3]);
                        }
                    }
                } else {
                    // Comment / application / plain text: skip.
                    skip_sub_blocks(data, &mut pos)?;
                }
            }
            0x2C => {
                // Image descriptor.
                if pos + 10 > data.len() {
                    return Err(corrupt("GIF", "truncated image descriptor"));
                }
                let left = u16::from_le_bytes([data[pos + 1], data[pos + 2]]) as u32;
                let top = u16::from_le_bytes([data[pos + 3], data[pos + 4]]) as u32;
                let w = u16::from_le_bytes([data[pos + 5], data[pos + 6]]) as u32;
                let h = u16::from_le_bytes([data[pos + 7], data[pos + 8]]) as u32;
                let iflags = data[pos + 9];
                pos += 10;
                if w == 0 || h == 0 {
                    return Err(corrupt("GIF", "zero-sized frame"));
                }
                if left + w > screen_w || top + h > screen_h {
                    return Err(corrupt("GIF", "frame outside the logical screen"));
                }

                let mut local: Vec<[u8; 4]> = Vec::new();
                if iflags & 0x80 != 0 {
                    let n = 2usize << (iflags & 0x07);
                    if pos + n * 3 > data.len() {
                        return Err(corrupt("GIF", "truncated local colour table"));
                    }
                    local.reserve(n);
                    for i in 0..n {
                        let o = pos + i * 3;
                        local.push([data[o], data[o + 1], data[o + 2], 255]);
                    }
                    pos += n * 3;
                }
                let palette: &[[u8; 4]] = if local.is_empty() { &global } else { &local };
                if palette.is_empty() {
                    return Err(corrupt("GIF", "no colour table"));
                }

                if pos >= data.len() {
                    return Err(corrupt("GIF", "missing LZW minimum code size"));
                }
                let min_code_size = data[pos];
                pos += 1;
                let lzw = read_sub_blocks(data, &mut pos)?;
                if !(2..=8).contains(&min_code_size) {
                    return Err(corrupt("GIF", "invalid LZW minimum code size"));
                }

                let indices = lzw_decode(&lzw, min_code_size, (w * h) as usize)?;
                frame = Some(composite(
                    palette,
                    &indices,
                    transparent,
                    left,
                    top,
                    w,
                    h,
                    screen_w,
                    screen_h,
                    iflags & 0x40 != 0,
                ));
                break; // first frame only
            }
            _ => {
                return Err(corrupt(
                    "GIF",
                    format!("unknown block introducer {:#04x}", data[pos]),
                ))
            }
        }
    }

    frame.ok_or_else(|| corrupt("GIF", "no image data"))
}

/// Concatenate the data sub-blocks starting at `pos`.
fn read_sub_blocks(data: &[u8], pos: &mut usize) -> Result<Vec<u8>, DecodeError> {
    let mut out = Vec::new();
    loop {
        if *pos >= data.len() {
            return Err(corrupt("GIF", "truncated data sub-blocks"));
        }
        let len = data[*pos] as usize;
        *pos += 1;
        if len == 0 {
            return Ok(out);
        }
        if *pos + len > data.len() {
            return Err(corrupt("GIF", "truncated data sub-block"));
        }
        out.extend_from_slice(&data[*pos..*pos + len]);
        *pos += len;
    }
}

/// Skip the data sub-blocks starting at `pos`.
fn skip_sub_blocks(data: &[u8], pos: &mut usize) -> Result<(), DecodeError> {
    loop {
        if *pos >= data.len() {
            return Err(corrupt("GIF", "truncated data sub-blocks"));
        }
        let len = data[*pos] as usize;
        *pos += 1;
        if len == 0 {
            return Ok(());
        }
        if *pos + len > data.len() {
            return Err(corrupt("GIF", "truncated data sub-block"));
        }
        *pos += len;
    }
}

/// Blit the frame's indices through the palette onto a transparent logical
/// screen, undoing the 4-pass interlace order on the way.
#[allow(clippy::too_many_arguments)]
fn composite(
    palette: &[[u8; 4]],
    indices: &[u8],
    transparent: Option<u8>,
    left: u32,
    top: u32,
    w: u32,
    h: u32,
    screen_w: u32,
    screen_h: u32,
    interlaced: bool,
) -> DecodedImage {
    let mut rgba = vec![0u8; screen_w as usize * screen_h as usize * 4];
    let sw = screen_w as usize;
    for fy in 0..h as usize {
        // Interlace pass order (GIF89a): rows 0,8,16.. then 4,12.. then
        // 2,6,10.. then 1,3,5,7..
        let src_y = if interlaced { interlace_row(fy, h) } else { fy };
        let row = &indices[src_y * w as usize..src_y * w as usize + w as usize];
        let oy = top as usize + fy;
        let dst = &mut rgba[oy * sw * 4 + left as usize * 4..oy * sw * 4 + (left + w) as usize * 4];
        for fx in 0..w as usize {
            let idx = row[fx] as usize;
            let mut px = palette.get(idx).copied().unwrap_or([0, 0, 0, 255]);
            if transparent == Some(row[fx]) {
                px[3] = 0;
            }
            dst[fx * 4..fx * 4 + 4].copy_from_slice(&px);
        }
    }
    DecodedImage {
        width: screen_w,
        height: screen_h,
        rgba,
    }
}

/// Map an interlaced output row back to its stored row.
fn interlace_row(out_row: usize, height: u32) -> usize {
    let h = height as usize;
    // Pass sizes: rows 0,8,16.. / 4,12,20.. / 2,6,10.. / 1,3,5,7..
    let p1 = ceil_div(h, 8);
    let p2 = p1 + ceil_div(h.saturating_sub(4), 8);
    let p3 = p2 + ceil_div(h.saturating_sub(2), 4);
    if out_row < p1 {
        return out_row * 8;
    }
    if out_row < p2 {
        return 4 + (out_row - p1) * 8;
    }
    if out_row < p3 {
        return 2 + (out_row - p2) * 4;
    }
    1 + (out_row - p3) * 2
}

fn ceil_div(n: usize, d: usize) -> usize {
    n.div_ceil(d)
}

/// GIF variable-length LZW decode into palette indices.
///
/// The decoder's dictionary always lags the encoder's by one entry (an entry
/// can only be added once the *next* code has been read), which is why the
/// code width grows when `next_code` reaches `1 << code_size` rather than
/// one step earlier.
fn lzw_decode(data: &[u8], min_code_size: u8, expected: usize) -> Result<Vec<u8>, DecodeError> {
    const MAX_CODES: usize = 4096;
    let clear = 1u16 << min_code_size;
    let eoi = clear + 1;

    let mut prefix = [0u16; MAX_CODES];
    let mut suffix = [0u8; MAX_CODES];
    let mut next_code = eoi + 1;
    let mut code_size = min_code_size + 1;
    let mut prev: Option<u16> = None;
    let mut bit_pos = 0usize;
    let mut out: Vec<u8> = Vec::with_capacity(expected);
    let mut stack = [0u8; MAX_CODES];

    let total_bits = data.len() * 8;
    while bit_pos + code_size as usize <= total_bits {
        let mut code = 0u16;
        for i in 0..code_size as usize {
            let bit = (data[(bit_pos + i) / 8] >> ((bit_pos + i) % 8)) & 1;
            code |= (bit as u16) << i;
        }
        bit_pos += code_size as usize;

        if code == clear {
            next_code = eoi + 1;
            code_size = min_code_size + 1;
            prev = None;
            continue;
        }
        if code == eoi {
            break;
        }

        // Resolve the code into a byte string (reversed onto `stack`).
        let mut sp = 0usize;
        let first: u8;
        if code < clear {
            first = code as u8;
            stack[sp] = code as u8;
            sp += 1;
        } else if (code as usize) < next_code as usize {
            let mut c = code as usize;
            while c >= clear as usize {
                stack[sp] = suffix[c];
                sp += 1;
                c = prefix[c] as usize;
            }
            first = c as u8;
            stack[sp] = c as u8;
            sp += 1;
        } else if code as usize == next_code as usize {
            // KwKwK: the code being defined right now.
            let mut c = match prev {
                Some(p) => p as usize,
                None => return Err(corrupt("GIF", "KwKwK code with no previous code")),
            };
            while c >= clear as usize {
                stack[sp] = suffix[c];
                sp += 1;
                c = prefix[c] as usize;
            }
            first = c as u8;
            stack[sp] = c as u8;
            sp += 1;
        } else {
            return Err(corrupt("GIF", format!("invalid LZW code {code}")));
        }

        for i in (0..sp).rev() {
            out.push(stack[i]);
        }

        if let Some(p) = prev {
            if (next_code as usize) < MAX_CODES {
                prefix[next_code as usize] = p;
                suffix[next_code as usize] = first;
                next_code += 1;
                if next_code as usize == 1 << code_size && code_size < 12 {
                    code_size += 1;
                }
            }
        }
        prev = Some(code);

        if out.len() >= expected {
            break;
        }
    }

    if out.len() < expected {
        return Err(corrupt(
            "GIF",
            format!("LZW stream produced {} of {expected} indices", out.len()),
        ));
    }
    out.truncate(expected);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::vectors;

    #[test]
    fn gif_first_frame_with_transparency() {
        let img = decode_gif(vectors::GIF_2X2_TRANSPARENT).expect("decode");
        assert_eq!((img.width, img.height), (2, 2));
        assert_eq!(&img.rgba[0..4], &[255, 0, 0, 255]);
        assert_eq!(&img.rgba[4..8], &[0, 255, 0, 255]);
        assert_eq!(&img.rgba[8..12], &[0, 0, 255, 255]);
        assert_eq!(&img.rgba[12..16], &[255, 255, 255, 0]); // transparent index
    }

    #[test]
    fn gif_opaque_palette() {
        let img = decode_gif(vectors::GIF_2X2_OPAQUE).expect("decode");
        assert_eq!(&img.rgba[0..4], &[1, 2, 3, 255]);
        assert_eq!(&img.rgba[4..8], &[4, 5, 6, 255]);
        assert_eq!(&img.rgba[8..12], &[7, 8, 9, 255]);
        assert_eq!(&img.rgba[12..16], &[10, 11, 12, 255]);
    }

    #[test]
    fn gif_larger_image_grows_the_dictionary() {
        let img = decode_gif(vectors::GIF_16X16).expect("decode");
        assert_eq!((img.width, img.height), (16, 16));
        // indices were (x*3 + y*5) % 16 over a 16-colour palette.
        for y in 0..16u32 {
            for x in 0..16u32 {
                let i = ((x * 3 + y * 5) % 16) as usize;
                let o = ((y * 16 + x) * 4) as usize;
                let pal = [i as u8 * 16, 255 - i as u8 * 16, (i as u8 * 16) / 2, 255];
                assert_eq!(&img.rgba[o..o + 4], &pal, "pixel ({x},{y})");
            }
        }
    }

    #[test]
    fn gif_interlace_row_order() {
        // 8 rows: pass 1 -> 0, pass 2 -> 4, pass 3 -> 2,6, pass 4 -> 1,3,5,7
        let order: Vec<usize> = (0..8).map(|r| interlace_row(r, 8)).collect();
        assert_eq!(order, vec![0, 4, 2, 6, 1, 3, 5, 7]);
    }

    #[test]
    fn gif_rejects_garbage() {
        assert!(decode_gif(b"GIF89a\x01\x00\x01\x00").is_err());
        assert!(decode_gif(b"not a gif at all").is_err());
    }
}
