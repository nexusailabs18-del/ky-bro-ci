//! Canvas 2D drawing state (KYVELIX-W96A).
//!
//! Everything `save()`/`restore()` round-trips lives here: the CTM, the
//! fill/stroke styles, line and text state, compositing, smoothing, shadows
//! and the clip list. The transform is kept as the raw Canvas `[a,b,c,d,e,f]`
//! sextuple in `f64` and only converted to a tiny-skia [`Transform`] at
//! raster time, so there is no ambiguity about pre/post concatenation.

use tiny_skia::{BlendMode, FilterQuality, Transform};

use super::color::Rgba;
use super::path::{CanvasPath, FillRule};

/// Canvas 2D affine transform, stored as `[a, b, c, d, e, f]`:
/// `x' = a*x + c*y + e`, `y' = b*x + d*y + f`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Matrix {
    pub a: f64,
    pub b: f64,
    pub c: f64,
    pub d: f64,
    pub e: f64,
    pub f: f64,
}

impl Default for Matrix {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Matrix {
    pub const IDENTITY: Matrix = Matrix {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    pub fn new(a: f64, b: f64, c: f64, d: f64, e: f64, f: f64) -> Self {
        Self { a, b, c, d, e, f }
    }

    pub fn is_identity(&self) -> bool {
        *self == Self::IDENTITY
    }

    pub fn is_invertible(&self) -> bool {
        (self.a * self.d - self.b * self.c).abs() > f64::EPSILON
    }

    /// Inverse, or the identity if singular.
    pub fn invert(&self) -> Self {
        let det = self.a * self.d - self.b * self.c;
        if det.abs() < f64::EPSILON {
            return Self::IDENTITY;
        }
        let inv = 1.0 / det;
        Self {
            a: self.d * inv,
            b: -self.b * inv,
            c: -self.c * inv,
            d: self.a * inv,
            e: (self.c * self.f - self.d * self.e) * inv,
            f: (self.b * self.e - self.a * self.f) * inv,
        }
    }

    /// Map a point through the matrix.
    pub fn map_point(&self, x: f64, y: f64) -> (f64, f64) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }

    /// `self * m` — the Canvas `transform()` post-multiplication.
    pub fn then(&self, m: &Matrix) -> Self {
        Self {
            a: self.a * m.a + self.c * m.b,
            b: self.b * m.a + self.d * m.b,
            c: self.a * m.c + self.c * m.d,
            d: self.b * m.c + self.d * m.d,
            e: self.a * m.e + self.c * m.f + self.e,
            f: self.b * m.e + self.d * m.f + self.f,
        }
    }

    /// Convert to a tiny-skia transform. tiny-skia's `from_row(sx, ky, kx,
    /// sy, tx, ty)` is exactly Canvas' `[a, b, c, d, e, f]`.
    pub fn to_skia(&self) -> Transform {
        Transform::from_row(
            self.a as f32,
            self.b as f32,
            self.c as f32,
            self.d as f32,
            self.e as f32,
            self.f as f32,
        )
    }
}

/// A paint source: a solid color, or a handle to a gradient/pattern object
/// owned by the context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Solid(Rgba),
    Gradient(u32),
    Pattern(u32),
}

impl Default for Style {
    fn default() -> Self {
        Style::Solid(Rgba::BLACK)
    }
}

/// What kind of gradient an object is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GradientKind {
    Linear {
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
    },
    Radial {
        x0: f64,
        y0: f64,
        r0: f64,
        x1: f64,
        y1: f64,
        r1: f64,
    },
    /// Not representable as a tiny-skia shader; approximated at paint time.
    Conic {
        start_angle: f64,
        x: f64,
        y: f64,
    },
}

/// A `CanvasGradient` object: a kind plus its colour stops.
#[derive(Clone, Debug)]
pub struct Gradient {
    pub kind: GradientKind,
    /// (offset 0..1, colour), kept in insertion order.
    pub stops: Vec<(f64, Rgba)>,
}

impl Gradient {
    /// The colour a degenerate/unsupported gradient resolves to.
    pub fn fallback_color(&self) -> Rgba {
        if self.stops.is_empty() {
            return Rgba::TRANSPARENT;
        }
        // Rounded average of the stops — the closest single colour to the
        // sweep.
        let (mut r, mut g, mut b, mut a) = (0u32, 0u32, 0u32, 0u32);
        for (_, c) in &self.stops {
            r += c.r as u32;
            g += c.g as u32;
            b += c.b as u32;
            a += c.a as u32;
        }
        let n = self.stops.len() as u32;
        let half = n / 2;
        Rgba::new(
            ((r + half) / n) as u8,
            ((g + half) / n) as u8,
            ((b + half) / n) as u8,
            ((a + half) / n) as u8,
        )
    }
}

/// How a pattern tiles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repetition {
    Repeat,
    RepeatX,
    RepeatY,
    NoRepeat,
}

/// A `CanvasPattern` object.
#[derive(Clone, Debug)]
pub struct PatternDef {
    /// Handle into the context's image table.
    pub image: u32,
    pub repetition: Repetition,
    /// The pattern's own transform (`setTransform`).
    pub matrix: Matrix,
}

/// Line cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineCap {
    Butt,
    Round,
    Square,
}

/// Line join.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineJoin {
    Miter,
    Round,
    Bevel,
}

/// Text alignment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextAlign {
    Start,
    End,
    Left,
    Right,
    Center,
}

/// Text baseline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextBaseline {
    Top,
    Hanging,
    Middle,
    Alphabetic,
    Ideographic,
    Bottom,
}

/// Text direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Ltr,
    Rtl,
    Inherit,
}

/// Line state.
#[derive(Clone, Debug)]
pub struct LineState {
    pub width: f64,
    pub cap: LineCap,
    pub join: LineJoin,
    pub miter_limit: f64,
    /// The dash list (empty = solid).
    pub dash: Vec<f64>,
    pub dash_offset: f64,
}

impl Default for LineState {
    fn default() -> Self {
        Self {
            width: 1.0,
            cap: LineCap::Butt,
            join: LineJoin::Miter,
            miter_limit: 10.0,
            dash: Vec::new(),
            dash_offset: 0.0,
        }
    }
}

/// Text state.
#[derive(Clone, Debug)]
pub struct TextState {
    pub size: f64,
    pub family: String,
    pub weight: u16,
    pub italic: bool,
    pub align: TextAlign,
    pub baseline: TextBaseline,
    pub direction: Direction,
    pub letter_spacing: f64,
}

impl Default for TextState {
    fn default() -> Self {
        Self {
            size: 10.0,
            family: "sans-serif".to_string(),
            weight: 400,
            italic: false,
            align: TextAlign::Start,
            baseline: TextBaseline::Alphabetic,
            direction: Direction::Inherit,
            letter_spacing: 0.0,
        }
    }
}

/// Shadow state. Shadows are modelled (offset + blur + colour) but only the
/// offset is honoured by the rasterizer — see the module docs.
#[derive(Clone, Copy, Debug)]
pub struct ShadowState {
    pub offset_x: f64,
    pub offset_y: f64,
    pub blur: f64,
    pub color: Rgba,
}

impl Default for ShadowState {
    fn default() -> Self {
        Self {
            offset_x: 0.0,
            offset_y: 0.0,
            blur: 0.0,
            color: Rgba::TRANSPARENT,
        }
    }
}

/// One entry of the clip stack: a path plus the rule it was clipped with.
#[derive(Clone, Debug)]
pub struct ClipEntry {
    pub path: CanvasPath,
    pub rule: FillRule,
}

/// The full saveable drawing state.
#[derive(Clone, Debug)]
pub struct CanvasState {
    pub matrix: Matrix,
    pub fill: Style,
    pub stroke: Style,
    pub line: LineState,
    pub text: TextState,
    pub global_alpha: f64,
    pub composite: BlendMode,
    pub smoothing_enabled: bool,
    pub smoothing_quality: FilterQuality,
    pub shadow: ShadowState,
    /// CSS filter string (parsed, not applied — see module docs).
    pub filter: String,
    pub clip: Vec<ClipEntry>,
}

impl Default for CanvasState {
    fn default() -> Self {
        Self {
            matrix: Matrix::IDENTITY,
            fill: Style::default(),
            stroke: Style::default(),
            line: LineState::default(),
            text: TextState::default(),
            global_alpha: 1.0,
            composite: BlendMode::SourceOver,
            smoothing_enabled: true,
            smoothing_quality: FilterQuality::Bilinear,
            shadow: ShadowState::default(),
            filter: String::new(),
            clip: Vec::new(),
        }
    }
}

/// Map a Canvas `globalCompositeOperation` string to a tiny-skia blend mode.
/// Unknown values leave the previous mode in place (spec: ignored).
pub fn parse_composite_op(s: &str) -> Option<BlendMode> {
    Some(match s.trim() {
        "source-over" => BlendMode::SourceOver,
        "source-in" => BlendMode::SourceIn,
        "source-out" => BlendMode::SourceOut,
        "source-atop" => BlendMode::SourceAtop,
        "destination-over" => BlendMode::DestinationOver,
        "destination-in" => BlendMode::DestinationIn,
        "destination-out" => BlendMode::DestinationOut,
        "destination-atop" => BlendMode::DestinationAtop,
        "lighter" => BlendMode::Plus,
        "copy" => BlendMode::Source,
        "xor" => BlendMode::Xor,
        "multiply" => BlendMode::Multiply,
        "screen" => BlendMode::Screen,
        "overlay" => BlendMode::Overlay,
        "darken" => BlendMode::Darken,
        "lighten" => BlendMode::Lighten,
        "color-dodge" => BlendMode::ColorDodge,
        "color-burn" => BlendMode::ColorBurn,
        "hard-light" => BlendMode::HardLight,
        "soft-light" => BlendMode::SoftLight,
        "difference" => BlendMode::Difference,
        "exclusion" => BlendMode::Exclusion,
        "hue" => BlendMode::Hue,
        "saturation" => BlendMode::Saturation,
        "color" => BlendMode::Color,
        "luminosity" => BlendMode::Luminosity,
        _ => return None,
    })
}

/// Parse a Canvas `font` shorthand into (size, family, weight, italic).
/// Falls back to 10px sans-serif for anything unparseable, per spec.
pub fn parse_font(s: &str) -> (f64, String, u16, bool) {
    let mut size: Option<f64> = None;
    let mut family = String::new();
    let mut weight: u16 = 400;
    let mut italic = false;
    for tok in s.split_whitespace() {
        let low = tok.to_ascii_lowercase();
        match low.as_str() {
            "italic" | "oblique" => italic = true,
            "bold" | "bolder" => weight = 700,
            "lighter" => weight = 300,
            _ => {
                if let Some(rest) = low.strip_suffix("px") {
                    if let Ok(v) = rest.parse::<f64>() {
                        size = Some(v);
                    }
                } else if let Some(rest) = low.strip_suffix("pt") {
                    if let Ok(v) = rest.parse::<f64>() {
                        size = Some(v * 96.0 / 72.0);
                    }
                } else if let Some(rest) = low.strip_suffix("em") {
                    if let Ok(v) = rest.parse::<f64>() {
                        size = Some(v * 16.0);
                    }
                } else if let Some(rest) = low.strip_suffix('%') {
                    if let Ok(v) = rest.parse::<f64>() {
                        size = Some(v / 100.0 * 16.0);
                    }
                } else if let Ok(v) = low.parse::<f64>() {
                    // A bare number is a keyword weight (100..900), not a size.
                    if (100.0..=900.0).contains(&v) && v.fract() == 0.0 {
                        weight = v as u16;
                    }
                } else if family.is_empty() {
                    family.push_str(tok);
                } else {
                    family.push(' ');
                    family.push_str(tok);
                }
            }
        }
    }
    let family = if family.is_empty() {
        "sans-serif".to_string()
    } else {
        family
    };
    (size.unwrap_or(10.0), family, weight, italic)
}

/// Parse a `letterSpacing` / `wordSpacing` value ("normal", "2px", "0.5em").
pub fn parse_spacing(s: &str) -> f64 {
    let t = s.trim();
    if t.eq_ignore_ascii_case("normal") {
        return 0.0;
    }
    if let Some(rest) = t.strip_suffix("px") {
        return rest.trim().parse().unwrap_or(0.0);
    }
    if let Some(rest) = t.strip_suffix("em") {
        return rest.trim().parse::<f64>().unwrap_or(0.0) * 16.0;
    }
    t.parse().unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix_multiply_matches_canvas_semantics() {
        // translate then scale: point (1,1) -> (10, 20)
        let m = Matrix::new(1.0, 0.0, 0.0, 1.0, 5.0, 10.0);
        let s = Matrix::new(2.0, 0.0, 0.0, 2.0, 0.0, 0.0);
        let r = m.then(&s);
        assert_eq!(r.map_point(1.0, 1.0), (7.0, 12.0));
    }

    #[test]
    fn matrix_invert_roundtrips() {
        let m = Matrix::new(2.0, 1.0, 0.5, 3.0, 7.0, -4.0);
        let inv = m.invert();
        let (x, y) = inv.map_point(0.0, 0.0);
        let (bx, by) = m.map_point(x, y);
        assert!((bx - 0.0).abs() < 1e-9);
        assert!((by - 0.0).abs() < 1e-9);
    }

    #[test]
    fn to_skia_maps_canvas_components() {
        let m = Matrix::new(2.0, 3.0, 4.0, 5.0, 6.0, 7.0);
        let t = m.to_skia();
        // sx=a, ky=b, kx=c, sy=d, tx=e, ty=f
        let mut pts = [tiny_skia::Point::from_xy(1.0, 0.0)];
        t.map_points(&mut pts);
        assert_eq!(pts[0], tiny_skia::Point::from_xy(8.0, 10.0));
    }

    #[test]
    fn composite_ops_map() {
        assert_eq!(
            parse_composite_op("source-over"),
            Some(BlendMode::SourceOver)
        );
        assert_eq!(parse_composite_op("lighter"), Some(BlendMode::Plus));
        assert_eq!(parse_composite_op("copy"), Some(BlendMode::Source));
        assert_eq!(parse_composite_op("hue"), Some(BlendMode::Hue));
        assert_eq!(parse_composite_op("bogus"), None);
    }

    #[test]
    fn font_parsing() {
        assert_eq!(
            parse_font("16px Arial"),
            (16.0, "Arial".to_string(), 400, false)
        );
        assert_eq!(
            parse_font("bold 12px serif"),
            (12.0, "serif".to_string(), 700, false)
        );
        assert_eq!(
            parse_font("italic 10pt monospace"),
            (13.333333333333334, "monospace".to_string(), 400, true)
        );
        assert_eq!(parse_font(""), (10.0, "sans-serif".to_string(), 400, false));
        assert_eq!(
            parse_font("20px \"Times New Roman\""),
            (20.0, "\"Times New Roman\"".to_string(), 400, false)
        );
    }

    #[test]
    fn spacing_parsing() {
        assert_eq!(parse_spacing("normal"), 0.0);
        assert_eq!(parse_spacing("2px"), 2.0);
        assert_eq!(parse_spacing("0.5em"), 8.0);
    }

    #[test]
    fn gradient_fallback_averages() {
        let g = Gradient {
            kind: GradientKind::Linear {
                x0: 0.0,
                y0: 0.0,
                x1: 10.0,
                y1: 0.0,
            },
            stops: vec![(0.0, Rgba::rgb(0, 0, 0)), (1.0, Rgba::rgb(255, 255, 255))],
        };
        assert_eq!(g.fallback_color(), Rgba::rgb(128, 128, 128));
    }
}
