//! Text layout + glyph rasterization (KYVELIX-W96A).
//!
//! Text uses the built-in 8x8 bitmap font ([`super::font::FONT8X8`]) rather
//! than a shaped font: no font file, no `rustybuzz` pipeline, no per-glyph
//! allocation. Each glyph is cached once as a tiny-skia [`Path`] of unit
//! rects in an 8x8 cell; drawing scales that path by `font_size / 8` and
//! fills it with the ordinary fill/stroke paint, so the CTM, clip, alpha and
//! composite op all apply exactly as they do to any other path.
//!
//! Metrics: monospace, advance = `font_size`, ascent = 7/8 em, descent =
//! 1/8 em.

use std::collections::HashMap;

use tiny_skia::{Path, PathBuilder, Transform};

use super::font::FONT8X8;
use super::state::{Matrix, TextAlign, TextBaseline};

/// Width/height of one glyph cell in the bitmap font.
pub const GLYPH_CELL: f64 = 8.0;

/// Ascent as a fraction of the font size.
pub const ASCENT: f64 = 7.0 / 8.0;
/// Descent as a fraction of the font size.
pub const DESCENT: f64 = 1.0 / 8.0;

/// Map a `char` to a font cell index. Non-ASCII and control characters fall
/// back to `?`; NUL and other control codes render as blanks.
pub fn glyph_index(c: char) -> Option<u8> {
    let cp = c as u32;
    if cp < 0x20 {
        return None;
    }
    if cp < 0x80 {
        return Some(cp as u8);
    }
    Some(b'?')
}

/// The cached 8x8-cell path for one glyph (unit rects, no transform).
pub fn glyph_path(c: char) -> Option<Path> {
    let idx = glyph_index(c)?;
    let rows = FONT8X8[idx as usize];
    let mut b = PathBuilder::new();
    for (row, bits) in rows.iter().enumerate() {
        let bits = *bits;
        if bits == 0 {
            continue;
        }
        for col in 0..8u32 {
            if bits & (1 << col) != 0 {
                b.push_rect(col as f32, row as f32, 1.0, 1.0);
            }
        }
    }
    b.finish()
}

/// Per-context glyph cache. Keyed by the byte value so a `HashMap<u8, _>`
/// is enough (non-ASCII all collapse onto `?`).
#[derive(Debug, Default)]
pub struct GlyphCache {
    entries: HashMap<u8, Option<Path>>,
}

impl GlyphCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&mut self, c: char) -> Option<&Path> {
        let idx = glyph_index(c)?;
        self.entries
            .entry(idx)
            .or_insert_with(|| glyph_path(c))
            .as_ref()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Laid-out text: the glyph runs plus the pen origin in user space.
#[derive(Clone, Debug)]
pub struct TextLayout {
    /// (char, pen x in user space) per glyph.
    pub glyphs: Vec<(char, f64)>,
    /// Total advance width in user space.
    pub width: f64,
    /// Font size used.
    pub size: f64,
    /// Letter spacing used.
    pub spacing: f64,
}

/// Lay out a single line of text whose pen starts at `x`.
///
/// The pen advances by `size + spacing` per character (monospace). The
/// returned [`TextLayout::width`] includes a trailing letter-space, matching
/// Chrome's `measureText`.
pub fn layout(text: &str, x: f64, size: f64, spacing: f64) -> TextLayout {
    let advance = size + spacing;
    let mut glyphs: Vec<(char, f64)> = Vec::with_capacity(text.chars().count());
    let mut pen = x;
    for c in text.chars() {
        glyphs.push((c, pen));
        pen += advance;
    }
    let n = glyphs.len() as f64;
    TextLayout {
        glyphs,
        width: n * advance,
        size,
        spacing,
    }
}

/// Resolve the baseline keyword into the y offset (relative to the origin
/// the caller passed) at which the alphabetic baseline sits.
pub fn baseline_offset(baseline: TextBaseline, size: f64) -> f64 {
    match baseline {
        TextBaseline::Top => size * ASCENT,
        TextBaseline::Hanging => size * ASCENT * 0.8,
        TextBaseline::Middle => size * (ASCENT - DESCENT) / 2.0,
        TextBaseline::Alphabetic => 0.0,
        TextBaseline::Ideographic => size * DESCENT,
        TextBaseline::Bottom => size * DESCENT,
    }
}

/// Resolve the alignment keyword into the x offset (relative to the origin
/// the caller passed) at which the pen starts.
pub fn align_offset(align: TextAlign, width: f64) -> f64 {
    match align {
        TextAlign::Start | TextAlign::Left => 0.0,
        TextAlign::End | TextAlign::Right => -width,
        TextAlign::Center => -width / 2.0,
    }
}

/// The transform that maps the 8x8 glyph cell onto the pen position, given
/// the CTM. Composed as `ctm * translate(pen) * scale(scale)`.
pub fn glyph_transform(ctm: &Matrix, pen_x: f64, baseline_y: f64, scale: f64) -> Transform {
    let local = Matrix::new(
        scale,
        0.0,
        0.0,
        scale,
        pen_x,
        baseline_y - GLYPH_CELL * scale,
    );
    ctm.then(&local).to_skia()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glyph_index_maps_ascii_and_falls_back() {
        assert_eq!(glyph_index('A'), Some(b'A'));
        assert_eq!(glyph_index('\n'), None);
        assert_eq!(glyph_index('é'), Some(b'?'));
    }

    #[test]
    fn glyph_paths_exist_for_printable_ascii() {
        // 0x21..0x7f all have ink; space (0x20) is legitimately blank and
        // tiny-skia refuses to build a zero-segment path, so it yields None.
        for c in 0x21u8..0x7f {
            assert!(glyph_path(c as char).is_some(), "missing glyph {c}");
        }
    }

    #[test]
    fn space_is_blank() {
        assert!(glyph_path(' ').is_none(), "space must draw nothing");
    }

    #[test]
    fn layout_advances_monospace() {
        let l = layout("ABC", 10.0, 16.0, 0.0);
        assert_eq!(l.glyphs.len(), 3);
        assert_eq!(l.glyphs[0].1, 10.0);
        assert_eq!(l.glyphs[1].1, 26.0);
        assert_eq!(l.glyphs[2].1, 42.0);
        assert_eq!(l.width, 48.0);
    }

    #[test]
    fn layout_with_letter_spacing() {
        let l = layout("AB", 0.0, 10.0, 2.0);
        assert_eq!(l.glyphs[1].1, 12.0);
        assert_eq!(l.width, 24.0);
    }

    #[test]
    fn layout_empty() {
        let l = layout("", 5.0, 12.0, 0.0);
        assert!(l.glyphs.is_empty());
        assert_eq!(l.width, 0.0);
    }

    #[test]
    fn baseline_offsets() {
        assert_eq!(baseline_offset(TextBaseline::Alphabetic, 16.0), 0.0);
        assert_eq!(baseline_offset(TextBaseline::Top, 16.0), 14.0);
        assert_eq!(baseline_offset(TextBaseline::Bottom, 16.0), 2.0);
        assert_eq!(baseline_offset(TextBaseline::Middle, 16.0), 6.0);
    }

    #[test]
    fn align_offsets() {
        assert_eq!(align_offset(TextAlign::Left, 100.0), 0.0);
        assert_eq!(align_offset(TextAlign::Right, 100.0), -100.0);
        assert_eq!(align_offset(TextAlign::Center, 100.0), -50.0);
    }

    #[test]
    fn glyph_transform_places_cell() {
        let t = glyph_transform(&Matrix::IDENTITY, 10.0, 20.0, 2.0);
        // Cell top-left maps to the pen position, one row above the ascent.
        let mut pts = [tiny_skia::Point::from_xy(0.0, 0.0)];
        t.map_points(&mut pts);
        assert_eq!(pts[0], tiny_skia::Point::from_xy(10.0, 20.0 - 16.0));
    }

    #[test]
    fn cache_dedupes() {
        let mut c = GlyphCache::new();
        assert!(c.get('A').is_some());
        assert!(c.get('A').is_some());
        assert_eq!(c.len(), 1);
        assert!(c.get('B').is_some());
        assert_eq!(c.len(), 2);
    }
}
