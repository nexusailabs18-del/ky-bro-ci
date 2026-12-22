//! Paint resolution: `Style` → tiny-skia `Paint` (KYVELIX-W96A).
//!
//! A Canvas style is one of a solid colour, a gradient object, or a pattern
//! object. Solid colours and gradients own their data and so produce a
//! `Shader<'static>`; a pattern borrows the source pixmap, so the whole
//! resolution is generic over a lifetime and the caller keeps the borrow of
//! its image table alive for exactly as long as the `Paint` is used.
//!
//! Callers destructure the context into disjoint field borrows first (see
//! [`crate::canvas2d::context`]), which is what makes the borrow checker
//! happy without any `unsafe`.

use std::collections::HashMap;

use tiny_skia::{
    FilterQuality, GradientStop, LinearGradient, Paint, Pattern, PixmapRef, RadialGradient, Shader,
    SpreadMode, Transform,
};

use super::color::Rgba;
use super::image::ImageSource;
use super::state::{CanvasState, Gradient, GradientKind, Matrix, PatternDef, Repetition, Style};

/// A resolved paint source.
pub enum PaintSource<'a> {
    /// Solid colour, with `globalAlpha` already folded in.
    Solid(Rgba),
    /// A gradient shader (its stops already carry `globalAlpha`).
    Gradient(Shader<'a>),
    /// A pattern: still needs the caller's pattern transform composed in.
    Pattern {
        pixmap: PixmapRef<'a>,
        spread: SpreadMode,
        quality: FilterQuality,
        opacity: f32,
        matrix: Matrix,
    },
}

/// Resolve a style into a paint source. Returns `None` when the handle is
/// unknown or the gradient is degenerate — the caller then skips the draw
/// (matching the spec's "nothing is painted").
pub fn resolve<'a>(
    style: Style,
    global_alpha: f64,
    gradients: &HashMap<u32, Gradient>,
    patterns: &HashMap<u32, PatternDef>,
    images: &'a HashMap<u32, ImageSource>,
) -> Option<PaintSource<'a>> {
    let alpha = global_alpha.clamp(0.0, 1.0);
    match style {
        Style::Solid(c) => Some(PaintSource::Solid(c.scale_alpha(alpha))),
        Style::Gradient(h) => {
            let g = gradients.get(&h)?;
            gradient_shader(g, alpha)
        }
        Style::Pattern(h) => {
            let p = patterns.get(&h)?;
            let img = images.get(&p.image)?;
            if img.is_empty() {
                return None;
            }
            let spread = match p.repetition {
                Repetition::Repeat | Repetition::RepeatX | Repetition::RepeatY => {
                    SpreadMode::Repeat
                }
                Repetition::NoRepeat => SpreadMode::Pad,
            };
            Some(PaintSource::Pattern {
                pixmap: img.pixmap.as_ref(),
                spread,
                quality: FilterQuality::Bilinear,
                opacity: alpha as f32,
                matrix: p.matrix,
            })
        }
    }
}

/// Build a gradient shader, or `None` when the gradient is degenerate.
///
/// `globalAlpha` is folded into every stop's colour so the shader itself
/// needs no separate alpha stage.
pub fn gradient_shader<'a>(g: &Gradient, alpha: f64) -> Option<PaintSource<'a>> {
    if g.stops.is_empty() {
        return None;
    }
    // tiny-skia expects stops ordered by position, and `GradientStop`'s
    // position has no public getter — so sort the raw pairs first.
    let mut raw: Vec<(f64, Rgba)> = g
        .stops
        .iter()
        .map(|(o, c)| (o.clamp(0.0, 1.0), c.scale_alpha(alpha)))
        .collect();
    raw.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let stops: Vec<GradientStop> = raw
        .into_iter()
        .map(|(o, c)| GradientStop::new(o as f32, c.to_color()))
        .collect();
    let ts = Transform::identity();
    match g.kind {
        GradientKind::Linear { x0, y0, x1, y1 } => {
            if (x1 - x0).hypot(y1 - y0) < 1e-6 {
                return None;
            }
            LinearGradient::new(
                tiny_skia::Point::from_xy(x0 as f32, y0 as f32),
                tiny_skia::Point::from_xy(x1 as f32, y1 as f32),
                stops,
                SpreadMode::Pad,
                ts,
            )
            .map(PaintSource::Gradient)
        }
        GradientKind::Radial {
            x0,
            y0,
            r0,
            x1,
            y1,
            r1,
        } => {
            // tiny-skia's radial gradient is a two-point conical with a
            // single radius, so only the r0 == 0 case (by far the common
            // one) maps onto it.
            if r0 != 0.0 || r1 <= 0.0 {
                return None;
            }
            RadialGradient::new(
                tiny_skia::Point::from_xy(x0 as f32, y0 as f32),
                tiny_skia::Point::from_xy(x1 as f32, y1 as f32),
                r1 as f32,
                stops,
                SpreadMode::Pad,
                ts,
            )
            .map(PaintSource::Gradient)
        }
        // No conic shader in tiny-skia.
        GradientKind::Conic { .. } => None,
    }
}

/// Turn a resolved source into a tiny-skia `Shader`, consuming it.
///
/// `pattern_transform` is composed *after* the pattern's own matrix so the
/// caller can map the source rect onto the destination rect.
pub fn into_shader(src: PaintSource<'_>, pattern_transform: Transform) -> Option<Shader<'_>> {
    match src {
        PaintSource::Solid(c) => Some(Shader::SolidColor(c.to_color())),
        PaintSource::Gradient(s) => Some(s),
        PaintSource::Pattern {
            pixmap,
            spread,
            quality,
            opacity,
            matrix,
        } => {
            let ts = pattern_transform.pre_concat(matrix.to_skia());
            Some(Pattern::new(pixmap, spread, quality, opacity, ts))
        }
    }
}

/// Build a ready-to-use tiny-skia [`Paint`] for `style`, folding in
/// `globalAlpha` and the current composite op.
pub fn make_paint<'a>(
    style: Style,
    state: &CanvasState,
    gradients: &HashMap<u32, Gradient>,
    patterns: &HashMap<u32, PatternDef>,
    images: &'a HashMap<u32, ImageSource>,
) -> Option<Paint<'a>> {
    let src = resolve(style, state.global_alpha, gradients, patterns, images)?;
    let shader = into_shader(src, Transform::identity())?;
    Some(Paint {
        shader,
        blend_mode: state.composite,
        anti_alias: true,
        force_hq_pipeline: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas2d::color::Rgba;
    use crate::canvas2d::state::Gradient;

    fn lin() -> Gradient {
        Gradient {
            kind: GradientKind::Linear {
                x0: 0.0,
                y0: 0.0,
                x1: 100.0,
                y1: 0.0,
            },
            stops: vec![(0.0, Rgba::rgb(255, 0, 0)), (1.0, Rgba::rgb(0, 0, 255))],
        }
    }

    #[test]
    fn solid_resolves_with_alpha() {
        let empty: HashMap<u32, ImageSource> = HashMap::new();
        let s = resolve(
            Style::Solid(Rgba::rgb(255, 0, 0)),
            0.5,
            &HashMap::new(),
            &HashMap::new(),
            &empty,
        );
        match s {
            Some(PaintSource::Solid(c)) => assert_eq!(c, Rgba::new(255, 0, 0, 128)),
            _ => panic!("expected solid"),
        }
    }

    #[test]
    fn linear_gradient_resolves() {
        let empty: HashMap<u32, ImageSource> = HashMap::new();
        let mut gs = HashMap::new();
        gs.insert(1, lin());
        let s = resolve(Style::Gradient(1), 1.0, &gs, &HashMap::new(), &empty);
        assert!(
            matches!(s, Some(PaintSource::Gradient(_))),
            "linear gradient must resolve"
        );
    }

    #[test]
    fn degenerate_gradients_rejected() {
        let empty: HashMap<u32, ImageSource> = HashMap::new();
        let mut gs = HashMap::new();
        gs.insert(
            1,
            Gradient {
                kind: GradientKind::Linear {
                    x0: 5.0,
                    y0: 5.0,
                    x1: 5.0,
                    y1: 5.0,
                },
                stops: vec![(0.0, Rgba::rgb(255, 0, 0)), (1.0, Rgba::rgb(0, 0, 255))],
            },
        );
        gs.insert(
            2,
            Gradient {
                kind: GradientKind::Radial {
                    x0: 0.0,
                    y0: 0.0,
                    r0: 5.0,
                    x1: 0.0,
                    y1: 0.0,
                    r1: 10.0,
                },
                stops: vec![(0.0, Rgba::rgb(255, 0, 0)), (1.0, Rgba::rgb(0, 0, 255))],
            },
        );
        gs.insert(
            3,
            Gradient {
                kind: GradientKind::Conic {
                    start_angle: 0.0,
                    x: 0.0,
                    y: 0.0,
                },
                stops: vec![(0.0, Rgba::rgb(255, 0, 0)), (1.0, Rgba::rgb(0, 0, 255))],
            },
        );
        for (h, name) in [
            (1, "zero-length linear"),
            (2, "r0 != 0 radial"),
            (3, "conic"),
        ] {
            assert!(
                resolve(Style::Gradient(h), 1.0, &gs, &HashMap::new(), &empty).is_none(),
                "{name} must not resolve"
            );
        }
    }

    #[test]
    fn radial_r0_zero_resolves() {
        let empty: HashMap<u32, ImageSource> = HashMap::new();
        let mut gs = HashMap::new();
        gs.insert(
            1,
            Gradient {
                kind: GradientKind::Radial {
                    x0: 50.0,
                    y0: 50.0,
                    r0: 0.0,
                    x1: 50.0,
                    y1: 50.0,
                    r1: 40.0,
                },
                stops: vec![(0.0, Rgba::rgb(255, 255, 255)), (1.0, Rgba::rgb(0, 0, 0))],
            },
        );
        assert!(matches!(
            resolve(Style::Gradient(1), 1.0, &gs, &HashMap::new(), &empty),
            Some(PaintSource::Gradient(_))
        ));
    }

    #[test]
    fn unknown_handle_is_none() {
        let empty: HashMap<u32, ImageSource> = HashMap::new();
        assert!(resolve(
            Style::Gradient(99),
            1.0,
            &HashMap::new(),
            &HashMap::new(),
            &empty
        )
        .is_none());
        assert!(resolve(
            Style::Pattern(99),
            1.0,
            &HashMap::new(),
            &HashMap::new(),
            &empty
        )
        .is_none());
    }

    #[test]
    fn make_paint_carries_composite_op() {
        let empty: HashMap<u32, ImageSource> = HashMap::new();
        let state = CanvasState {
            composite: tiny_skia::BlendMode::Multiply,
            ..CanvasState::default()
        };
        let p = make_paint(
            Style::Solid(Rgba::rgb(1, 2, 3)),
            &state,
            &HashMap::new(),
            &HashMap::new(),
            &empty,
        )
        .expect("paint");
        assert_eq!(p.blend_mode, tiny_skia::BlendMode::Multiply);
        assert!(p.anti_alias);
    }
}
