//! GL texture objects + sampling (KYVELIX-W88A).
//!
//! RGBA8 storage, nearest / linear filtering and the four wrap modes. This
//! is the surface `texture2D` in the GLSL interpreter reads through
//! [`crate::gl::Texture`]; mipmaps are not modelled (`generateMipmap` is a
//! no-op that keeps the texture complete).

use crate::glsl::value::Val;

pub const NEAREST: u32 = 0x2600;
pub const LINEAR: u32 = 0x2601;
pub const NEAREST_MIPMAP_NEAREST: u32 = 0x2700;
pub const LINEAR_MIPMAP_NEAREST: u32 = 0x2701;
pub const NEAREST_MIPMAP_LINEAR: u32 = 0x2702;
pub const LINEAR_MIPMAP_LINEAR: u32 = 0x2703;

pub const REPEAT: u32 = 0x2901;
pub const CLAMP_TO_EDGE: u32 = 0x812F;
pub const MIRRORED_REPEAT: u32 = 0x8370;

/// A 2D texture. `data` is tightly packed RGBA8, row 0 == t = 0.
#[derive(Debug, Clone)]
pub struct Texture {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    pub min_filter: u32,
    pub mag_filter: u32,
    pub wrap_s: u32,
    pub wrap_t: u32,
    /// Set by `texStorage2D` / `texStorage3D`: the level-0 image is now
    /// immutable, so a later `texImage2D` redefinition is an
    /// `INVALID_OPERATION` (only `texSubImage2D` may still write).
    pub immutable: bool,
}

impl Default for Texture {
    fn default() -> Self {
        Texture {
            width: 0,
            height: 0,
            data: Vec::new(),
            min_filter: NEAREST_MIPMAP_LINEAR,
            mag_filter: LINEAR,
            wrap_s: REPEAT,
            wrap_t: REPEAT,
            immutable: false,
        }
    }
}

impl Texture {
    /// A 1x1 opaque-black texture — the sentinel for unbound sampler units
    /// (GL returns black for sampling an incomplete texture).
    pub fn sentinel() -> Self {
        Texture {
            width: 1,
            height: 1,
            data: vec![0, 0, 0, 255],
            min_filter: NEAREST,
            mag_filter: NEAREST,
            wrap_s: CLAMP_TO_EDGE,
            wrap_t: CLAMP_TO_EDGE,
            immutable: false,
        }
    }

    pub fn is_complete(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.data.len() == (self.width * self.height * 4) as usize
    }

    fn wrap(&self, mode: u32, x: f64, size: u32) -> f64 {
        let n = size as f64;
        match mode {
            CLAMP_TO_EDGE => x.clamp(0.0, n - 1.0),
            MIRRORED_REPEAT => {
                let m = x.rem_euclid(2.0 * n);
                if m < n {
                    m
                } else {
                    2.0 * n - 1.0 - m
                }
            }
            _ => x.rem_euclid(n), // REPEAT
        }
    }

    fn texel(&self, x: u32, y: u32) -> [f64; 4] {
        let i = ((y * self.width + x) * 4) as usize;
        if i + 3 >= self.data.len() {
            return [0.0, 0.0, 0.0, 1.0];
        }
        [
            self.data[i] as f64 / 255.0,
            self.data[i + 1] as f64 / 255.0,
            self.data[i + 2] as f64 / 255.0,
            self.data[i + 3] as f64 / 255.0,
        ]
    }

    /// Raw RGBA8 texel at integer `(x, y)`, clamped to the texture bounds —
    /// the ES 3.00 `texelFetch` path (no filtering, no wrapping). Incomplete
    /// textures read opaque black, matching `sample`.
    pub fn fetch(&self, x: u32, y: u32) -> [u8; 4] {
        if !self.is_complete() {
            return [0, 0, 0, 255];
        }
        let x = x.min(self.width - 1);
        let y = y.min(self.height - 1);
        let i = ((y * self.width + x) * 4) as usize;
        if i + 3 >= self.data.len() {
            return [0, 0, 0, 255];
        }
        [
            self.data[i],
            self.data[i + 1],
            self.data[i + 2],
            self.data[i + 3],
        ]
    }

    /// Sample at normalized `(s, t)`. Returns a vec4 (straight alpha — the
    /// default `UNPACK_PREMULTIPLY_ALPHA_WEBGL = false` model).
    pub fn sample(&self, s: f64, t: f64) -> Val {
        if !self.is_complete() {
            return Val::Vec(vec![0.0, 0.0, 0.0, 1.0]);
        }
        let linear = matches!(
            self.mag_filter,
            LINEAR | LINEAR_MIPMAP_LINEAR | LINEAR_MIPMAP_NEAREST
        );
        let fx = self.wrap(self.wrap_s, s * self.width as f64 - 0.5, self.width);
        let fy = self.wrap(self.wrap_t, t * self.height as f64 - 0.5, self.height);
        if !linear {
            let x = (fx + 0.5).floor().clamp(0.0, self.width as f64 - 1.0) as u32;
            let y = (fy + 0.5).floor().clamp(0.0, self.height as f64 - 1.0) as u32;
            return Val::Vec(self.texel(x, y).to_vec());
        }
        // Bilinear over the 2x2 neighbourhood.
        let x0 = fx.floor();
        let y0 = fy.floor();
        let tx = fx - x0;
        let ty = fy - y0;
        let x1 = (x0 as i64 + 1).clamp(0, self.width as i64 - 1) as u32;
        let y1 = (y0 as i64 + 1).clamp(0, self.height as i64 - 1) as u32;
        let x0 = (x0 as i64).clamp(0, self.width as i64 - 1) as u32;
        let y0 = (y0 as i64).clamp(0, self.height as i64 - 1) as u32;
        let t00 = self.texel(x0, y0);
        let t10 = self.texel(x1, y0);
        let t01 = self.texel(x0, y1);
        let t11 = self.texel(x1, y1);
        let mut out = Vec::with_capacity(4);
        for c in 0..4 {
            let a = t00[c] + (t10[c] - t00[c]) * tx;
            let b = t01[c] + (t11[c] - t01[c]) * tx;
            out.push(a + (b - a) * ty);
        }
        Val::Vec(out)
    }
}
