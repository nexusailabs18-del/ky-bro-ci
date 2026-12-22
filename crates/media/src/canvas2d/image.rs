//! Image sources for `drawImage` / `createPattern` (KYVELIX-W96A).
//!
//! An [`ImageSource`] owns a tiny-skia [`Pixmap`] (premultiplied RGBA8, the
//! rasterizer's native layout). Callers hand us *straight* RGBA — that is
//! what `<img>` decode, `getImageData` and canvas snapshots produce — and we
//! premultiply once on the way in.

use tiny_skia::Pixmap;

/// A decoded/raster image that can be drawn or used as a pattern.
#[derive(Clone, Debug)]
pub struct ImageSource {
    pub width: u32,
    pub height: u32,
    /// Premultiplied RGBA8, row-major, top-left origin.
    pub pixmap: Pixmap,
}

/// Largest image we will hold, in pixels.
pub const MAX_IMAGE_PIXELS: u64 = 4_194_304;

/// Premultiply one straight-RGBA pixel.
#[inline]
pub fn premultiply_pixel(r: u8, g: u8, b: u8, a: u8) -> [u8; 4] {
    match a {
        255 => [r, g, b, 255],
        0 => [0, 0, 0, 0],
        _ => {
            let af = a as f64 / 255.0;
            [
                (r as f64 * af + 0.5) as u8,
                (g as f64 * af + 0.5) as u8,
                (b as f64 * af + 0.5) as u8,
                a,
            ]
        }
    }
}

/// Un-premultiply one premultiplied-RGBA pixel.
///
/// Premultiplied storage guarantees `a == 0 ⇒ rgb == 0`, so a fully
/// transparent pixel always comes back as transparent black: any stale
/// colour bytes riding along in the source are dropped instead of leaking
/// into straight-alpha output (KYVELIX-W147A). `a == 255` is the identity
/// (no division, no rounding drift).
#[inline]
pub fn unpremultiply_pixel(px: [u8; 4]) -> [u8; 4] {
    let [r, g, b, a] = px;
    match a {
        255 => [r, g, b, 255],
        0 => [0, 0, 0, 0],
        _ => {
            let af = a as f64 / 255.0;
            [
                ((r as f64 / af) + 0.5).min(255.0) as u8,
                ((g as f64 / af) + 0.5).min(255.0) as u8,
                ((b as f64 / af) + 0.5).min(255.0) as u8,
                a,
            ]
        }
    }
}

impl ImageSource {
    /// Build from straight (non-premultiplied) RGBA8 bytes.
    /// Returns `None` for a zero size, a short buffer, or an oversized image.
    pub fn from_straight_rgba(width: u32, height: u32, data: &[u8]) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        if width as u64 * height as u64 > MAX_IMAGE_PIXELS {
            return None;
        }
        let n = width as usize * height as usize;
        if data.len() < n * 4 {
            return None;
        }
        let mut pixmap = Pixmap::new(width, height)?;
        let dst = pixmap.data_mut();
        for i in 0..n {
            let p = premultiply_pixel(
                data[i * 4],
                data[i * 4 + 1],
                data[i * 4 + 2],
                data[i * 4 + 3],
            );
            dst[i * 4..i * 4 + 4].copy_from_slice(&p);
        }
        Some(Self {
            width,
            height,
            pixmap,
        })
    }

    /// Build from premultiplied RGBA8 bytes (a raw copy).
    pub fn from_premultiplied(width: u32, height: u32, data: &[u8]) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        if width as u64 * height as u64 > MAX_IMAGE_PIXELS {
            return None;
        }
        let need = width as usize * height as usize * 4;
        if data.len() < need {
            return None;
        }
        let mut pixmap = Pixmap::new(width, height)?;
        pixmap.data_mut()[..need].copy_from_slice(&data[..need]);
        Some(Self {
            width,
            height,
            pixmap,
        })
    }

    /// Adopt an already-premultiplied pixmap (e.g. a canvas snapshot).
    pub fn from_pixmap(pixmap: Pixmap) -> Self {
        Self {
            width: pixmap.width(),
            height: pixmap.height(),
            pixmap,
        }
    }

    /// Build from a real decoded image (KYVELIX-W115A).
    ///
    /// [`crate::image::decode`] already produced straight RGBA8, so this is
    /// `from_straight_rgba` with the dimensions taken from the file.
    pub fn from_decoded(img: crate::image::DecodedImage) -> Option<Self> {
        Self::from_straight_rgba(img.width, img.height, &img.rgba)
    }

    /// Decode encoded image bytes (PNG/JPEG/GIF/BMP/ICO) and build a source.
    /// Returns `None` for anything the decoder rejects.
    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        Self::from_decoded(crate::image::decode(data).ok()?)
    }

    /// Straight RGBA8 copy of the image.
    pub fn to_straight_rgba(&self) -> Vec<u8> {
        let n = self.width as usize * self.height as usize;
        let mut out = Vec::with_capacity(n * 4);
        let src = self.pixmap.data();
        for i in 0..n {
            let p =
                unpremultiply_pixel([src[i * 4], src[i * 4 + 1], src[i * 4 + 2], src[i * 4 + 3]]);
            out.extend_from_slice(&p);
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn straight_roundtrip_opaque() {
        // Opaque colours: premultiplied == straight, so the round trip is exact.
        let data: Vec<u8> = vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let img = ImageSource::from_straight_rgba(2, 2, &data).expect("img");
        assert_eq!(img.width, 2);
        assert_eq!(img.height, 2);
        assert_eq!(img.to_straight_rgba(), data);
    }

    #[test]
    fn premultiply_halves_alpha() {
        let p = premultiply_pixel(255, 255, 255, 128);
        // 255 * 128/255 == 128 (rounded)
        assert_eq!(p, [128, 128, 128, 128]);
        assert_eq!(unpremultiply_pixel(p), [255, 255, 255, 128]);
    }

    #[test]
    fn premultiply_edge_cases() {
        assert_eq!(premultiply_pixel(200, 100, 50, 255), [200, 100, 50, 255]);
        assert_eq!(premultiply_pixel(200, 100, 50, 0), [0, 0, 0, 0]);
        assert_eq!(unpremultiply_pixel([0, 0, 0, 0]), [0, 0, 0, 0]);
        assert_eq!(unpremultiply_pixel([10, 20, 30, 255]), [10, 20, 30, 255]);
    }

    /// KYVELIX-W147A regression: premultiplied storage guarantees
    /// `a == 0 ⇒ rgb == 0`, so un-premultiplying a fully transparent pixel
    /// must return transparent black even when stale colour bytes ride
    /// along in the source. (The old `255 | 0` arm leaked them.)
    #[test]
    fn unpremultiply_zero_alpha_drops_stale_rgb() {
        assert_eq!(unpremultiply_pixel([0, 0, 0, 0]), [0, 0, 0, 0]);
        assert_eq!(unpremultiply_pixel([200, 100, 50, 0]), [0, 0, 0, 0]);
        assert_eq!(unpremultiply_pixel([255, 255, 255, 0]), [0, 0, 0, 0]);
        // Alpha is preserved; only the colour is dropped.
        let p = unpremultiply_pixel([1, 2, 3, 0]);
        assert_eq!(p[3], 0);
    }

    /// The storage side of the invariant: premultiply never emits a colour
    /// channel above alpha, and `a == 0` always zeroes the colour.
    #[test]
    fn premultiply_storage_invariant_all_alphas() {
        const RGB: [(u8, u8, u8); 5] = [
            (0, 0, 0),
            (255, 255, 255),
            (200, 100, 50),
            (1, 254, 127),
            (17, 3, 250),
        ];
        for a in 0u16..=255 {
            let a = a as u8;
            for (r, g, b) in RGB {
                let p = premultiply_pixel(r, g, b, a);
                assert_eq!(p[3], a, "alpha must survive premultiply");
                if a == 0 {
                    assert_eq!(p, [0, 0, 0, 0], "a == 0 must premultiply to zeros");
                } else {
                    assert!(
                        p[0] <= a && p[1] <= a && p[2] <= a,
                        "premultiplied channels must not exceed alpha: {p:?} for a = {a}"
                    );
                }
                if a == 255 {
                    assert_eq!(p, [r, g, b, 255], "a == 255 is the identity");
                }
            }
        }
    }

    /// Round-trip audit for every alpha value (KYVELIX-W147A): alpha is
    /// preserved exactly, `a == 255` is lossless, `a == 0` collapses to
    /// transparent black, and every other alpha loses at most the 8-bit
    /// premultiplied quantisation step (`|out - in| < 0.5/a + 1`).
    #[test]
    fn premultiply_unpremultiply_roundtrip_all_alphas() {
        const RGB: [(u8, u8, u8); 6] = [
            (0, 0, 0),
            (255, 255, 255),
            (200, 100, 50),
            (1, 254, 127),
            (128, 128, 128),
            (255, 0, 0),
        ];
        for a in 0u16..=255 {
            let a = a as u8;
            for (r, g, b) in RGB {
                let p = premultiply_pixel(r, g, b, a);
                let u = unpremultiply_pixel(p);
                assert_eq!(u[3], a, "alpha must survive the round trip (a = {a})");
                if a == 255 {
                    assert_eq!(u, [r, g, b, 255], "opaque round trip is exact");
                } else if a == 0 {
                    assert_eq!(
                        u,
                        [0, 0, 0, 0],
                        "transparent round trip is transparent black"
                    );
                } else {
                    let af = a as f64 / 255.0;
                    // Quantisation bound with slack for f64 rounding dust.
                    let bound = (0.5 / af + 2.0).ceil() as i32;
                    for c in 0..3 {
                        let delta = (u[c] as i32 - [r, g, b][c] as i32).abs();
                        assert!(
                            delta <= bound,
                            "channel {c} drifted {delta} > {bound} for rgb = ({r},{g},{b}), a = {a}"
                        );
                    }
                }
            }
        }
    }

    /// The two low-alpha extremes called out by the W147A audit: `a == 1`
    /// premultiplied storage can only represent two levels (0 / 255), and
    /// `a == 255` must stay exact.
    #[test]
    fn roundtrip_extreme_alphas() {
        // a == 1: only {0, 255} is representable after premultiplication.
        for r in [0u8, 1, 127, 128, 200, 254, 255] {
            let p = premultiply_pixel(r, r, r, 1);
            assert!(
                p[0] <= 1,
                "a == 1 premultiplied channel must be 0 or 1, got {p:?}"
            );
            let u = unpremultiply_pixel(p);
            assert_eq!(u[3], 1);
            assert!(
                u[0] == 0 || u[0] == 255,
                "a == 1 straight value is 0 or 255, got {u:?}"
            );
        }
        // a == 255: exact identity in both directions.
        for &(r, g, b) in &[(0, 0, 0), (255, 255, 255), (18, 52, 86)] {
            assert_eq!(
                unpremultiply_pixel(premultiply_pixel(r, g, b, 255)),
                [r, g, b, 255]
            );
        }
    }

    /// Inconsistent premultiplied input (colour above alpha) must clamp,
    /// never panic or wrap.
    #[test]
    fn unpremultiply_clamps_inconsistent_input() {
        assert_eq!(unpremultiply_pixel([255, 255, 255, 1]), [255, 255, 255, 1]);
        assert_eq!(unpremultiply_pixel([255, 0, 0, 128]), [255, 0, 0, 128]);
    }

    /// The invariant end-to-end through `ImageSource`: straight input with
    /// `a == 0` pixels carrying colour comes back as transparent black.
    #[test]
    fn image_source_roundtrip_zero_alpha() {
        let data: Vec<u8> = vec![
            200, 100, 50, 0, // transparent but coloured
            255, 255, 255, 128, // 50% white
            10, 20, 30, 255, // opaque
            0, 0, 0, 0,
        ];
        let img = ImageSource::from_straight_rgba(2, 2, &data).expect("img");
        let out = img.to_straight_rgba();
        assert_eq!(
            &out[0..4],
            &[0, 0, 0, 0],
            "a == 0 must read back transparent black"
        );
        assert_eq!(&out[4..8], &[255, 255, 255, 128], "50% white round-trips");
        assert_eq!(
            &out[8..12],
            &[10, 20, 30, 255],
            "opaque round-trips exactly"
        );
        assert_eq!(&out[12..16], &[0, 0, 0, 0]);
    }

    #[test]
    fn rejects_bad_input() {
        assert!(ImageSource::from_straight_rgba(0, 4, &[0; 16]).is_none());
        assert!(ImageSource::from_straight_rgba(2, 2, &[0; 4]).is_none());
        assert!(ImageSource::from_straight_rgba(4096, 4096, &vec![0; 4096 * 4096 * 4]).is_none());
    }
}
