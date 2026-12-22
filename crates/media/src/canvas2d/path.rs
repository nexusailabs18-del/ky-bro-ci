//! Canvas 2D path model (KYVELIX-W96A).
//!
//! The path is kept as a flat list of [`PathSeg`] in *user space* (the CTM is
//! applied once, at raster time) rather than as a tiny-skia `Path`. That buys
//! three things the rasterizer cannot give us directly:
//!
//! * the HTML "ensure there is a subpath" rules — `lineTo` on an empty path
//!   becomes a `moveTo`, `quadraticCurveTo`/`bezierCurveTo` seed the subpath
//!   from their control point, `arcTo` from the corner point;
//! * `closePath()` / `rect()` leave the path in a "no current subpath" state
//!   so the next `lineTo` starts a fresh subpath instead of drawing from the
//!   closing point (this is what the spec's *need new subpath* flag models);
//! * hit testing (`isPointInPath` / `isPointInStroke`) without rasterizing.
//!
//! [`CanvasPath::to_skia`] is the single conversion point to tiny-skia.

use tiny_skia::{Path, PathBuilder, Point};

/// Re-exported so callers never need to name tiny-skia for a fill rule.
pub use tiny_skia::FillRule;

/// One segment, in user space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PathSeg {
    MoveTo(f64, f64),
    LineTo(f64, f64),
    QuadTo(f64, f64, f64, f64),
    CubicTo(f64, f64, f64, f64, f64, f64),
    Close,
}

/// A Canvas 2D path: an ordered list of subpaths.
#[derive(Clone, Debug, Default)]
pub struct CanvasPath {
    segs: Vec<PathSeg>,
    /// Last point added (the "current point").
    last: (f64, f64),
    /// First point of the current subpath.
    start: (f64, f64),
    /// Whether a subpath is currently open. `false` right after `closePath()`
    /// / `rect()` / on a fresh path.
    open: bool,
}

/// Maximum segments in one path — a guard against a page building an
/// unbounded path in a loop.
pub const MAX_SEGS: usize = 200_000;

impl CanvasPath {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.segs.is_empty()
    }

    pub fn segs(&self) -> &[PathSeg] {
        &self.segs
    }

    /// Current point (0,0 when the path is empty).
    pub fn current_point(&self) -> (f64, f64) {
        self.last
    }

    /// Drop every subpath (`beginPath`).
    pub fn clear(&mut self) {
        self.segs.clear();
        self.last = (0.0, 0.0);
        self.start = (0.0, 0.0);
        self.open = false;
    }

    fn push(&mut self, s: PathSeg) {
        if self.segs.len() >= MAX_SEGS {
            return;
        }
        self.segs.push(s);
    }

    /// `moveTo` — always starts a new subpath.
    pub fn move_to(&mut self, x: f64, y: f64) {
        self.push(PathSeg::MoveTo(x, y));
        self.last = (x, y);
        self.start = (x, y);
        self.open = true;
    }

    /// `lineTo` — seeds a subpath from (x, y) when none is open.
    pub fn line_to(&mut self, x: f64, y: f64) {
        if !self.open {
            self.move_to(x, y);
            return;
        }
        self.push(PathSeg::LineTo(x, y));
        self.last = (x, y);
    }

    /// `quadraticCurveTo` — seeds the subpath from the *control* point.
    pub fn quad_to(&mut self, cpx: f64, cpy: f64, x: f64, y: f64) {
        if !self.open {
            self.move_to(cpx, cpy);
        }
        self.push(PathSeg::QuadTo(cpx, cpy, x, y));
        self.last = (x, y);
    }

    /// `bezierCurveTo` — seeds the subpath from the *first control* point.
    pub fn cubic_to(&mut self, cp1x: f64, cp1y: f64, cp2x: f64, cp2y: f64, x: f64, y: f64) {
        if !self.open {
            self.move_to(cp1x, cp1y);
        }
        self.push(PathSeg::CubicTo(cp1x, cp1y, cp2x, cp2y, x, y));
        self.last = (x, y);
    }

    /// `closePath` — closes the subpath and leaves the path with no open
    /// subpath, so a following `lineTo` starts fresh.
    pub fn close(&mut self) {
        if !self.open {
            return;
        }
        self.push(PathSeg::Close);
        self.last = self.start;
        self.open = false;
    }

    /// `rect` — a new closed rectangular subpath, then a fresh single-point
    /// subpath at (x, y) (per spec, so a following `lineTo` does not connect
    /// back to the rectangle).
    pub fn rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        self.move_to(x, y);
        self.push(PathSeg::LineTo(x + w, y));
        self.push(PathSeg::LineTo(x + w, y + h));
        self.push(PathSeg::LineTo(x, y + h));
        self.push(PathSeg::Close);
        self.last = (x, y);
        self.start = (x, y);
        self.open = false;
    }

    /// `arc` / `ellipse` — connects the current point to the arc start with a
    /// straight line when a subpath is open, then emits the arc.
    #[allow(clippy::too_many_arguments)]
    pub fn ellipse(
        &mut self,
        cx: f64,
        cy: f64,
        rx: f64,
        ry: f64,
        rotation: f64,
        start: f64,
        end: f64,
        ccw: bool,
    ) {
        if !(rx.is_finite() && ry.is_finite()) || rx < 0.0 || ry < 0.0 {
            return;
        }
        if rx == 0.0 || ry == 0.0 {
            // Degenerate: a single point at the ellipse centre.
            let p = ellipse_point(cx, cy, rx, ry, rotation, start);
            if self.open {
                self.push(PathSeg::LineTo(p.0, p.1));
            } else {
                self.move_to(p.0, p.1);
            }
            return;
        }

        // Normalise the sweep. In canvas' y-down space an increasing angle
        // runs clockwise on screen, so `counterclockwise` means decreasing.
        let raw = end - start;
        let full = if ccw {
            start - end >= TAU
        } else {
            end - start >= TAU
        };
        let delta = if full {
            if ccw {
                -TAU
            } else {
                TAU
            }
        } else if ccw {
            // Fold into (-TAU, 0].
            let mut d = raw;
            while d > 0.0 {
                d -= TAU;
            }
            while d <= -TAU {
                d += TAU;
            }
            d
        } else {
            // Fold into (0, TAU).
            let mut d = raw;
            while d < 0.0 {
                d += TAU;
            }
            while d >= TAU {
                d -= TAU;
            }
            d
        };

        let start_pt = ellipse_point(cx, cy, rx, ry, rotation, start);
        if self.open {
            self.push(PathSeg::LineTo(start_pt.0, start_pt.1));
        } else {
            self.move_to(start_pt.0, start_pt.1);
        }
        if delta == 0.0 {
            // start == end: the connecting line is all the spec asks for.
            return;
        }

        // Emit the arc as cubic segments of at most PI/2 each.
        let n = ((delta.abs() / (PI / 2.0)).ceil() as usize).clamp(1, 512);
        let step = delta / n as f64;
        let mut a = start;
        for _ in 0..n {
            let b = a + step;
            let (p0, p1, p2, p3) = ellipse_cubic(cx, cy, rx, ry, rotation, a, b);
            self.push(PathSeg::CubicTo(p1.0, p1.1, p2.0, p2.1, p3.0, p3.1));
            let _ = p0;
            a = b;
        }
        self.last = ellipse_point(cx, cy, rx, ry, rotation, start + delta);
    }

    /// `arcTo` — the rounded-corner construction from the spec.
    pub fn arc_to(&mut self, x1: f64, y1: f64, x2: f64, y2: f64, r: f64) {
        if !self.open {
            self.move_to(x1, y1);
            return;
        }
        let (x0, y0) = self.last;
        // Degenerate corner, zero radius, or collinear: a plain line.
        if (x0, y0) == (x1, y1) || (x1, y1) == (x2, y2) || r == 0.0 {
            self.line_to(x1, y1);
            return;
        }
        let v1 = (x0 - x1, y0 - y1);
        let v2 = (x2 - x1, y2 - y1);
        let l1 = v1.0.hypot(v1.1);
        let l2 = v2.0.hypot(v2.1);
        if l1 == 0.0 || l2 == 0.0 {
            self.line_to(x1, y1);
            return;
        }
        let v1 = (v1.0 / l1, v1.1 / l1);
        let v2 = (v2.0 / l2, v2.1 / l2);
        let cross = v1.0 * v2.1 - v1.1 * v2.0;
        if cross.abs() < 1e-12 {
            // Collinear.
            self.line_to(x1, y1);
            return;
        }
        let cos_t = (v1.0 * v2.0 + v1.1 * v2.1).clamp(-1.0, 1.0);
        let theta = cos_t.acos();
        if theta <= 1e-9 {
            self.line_to(x1, y1);
            return;
        }
        let half = theta / 2.0;
        let tan_len = r / half.tan();
        // Tangent points.
        let t1 = (x1 + v1.0 * tan_len, y1 + v1.1 * tan_len);
        let t2 = (x1 + v2.0 * tan_len, y1 + v2.1 * tan_len);
        // Centre: offset from the corner along the bisector.
        let bis = (v1.0 + v2.0, v1.1 + v2.1);
        let bl = bis.0.hypot(bis.1);
        if bl < 1e-12 {
            self.line_to(x1, y1);
            return;
        }
        let off = r / half.sin();
        let centre = (x1 + bis.0 / bl * off, y1 + bis.1 / bl * off);

        self.line_to(t1.0, t1.1);

        // Pick the sweep direction whose tangent at t1 matches the travel
        // direction (-v1).
        let n = (t1.0 - centre.0, t1.1 - centre.1);
        let nl = n.0.hypot(n.1);
        if nl < 1e-12 {
            self.line_to(t2.0, t2.1);
            return;
        }
        let n = (n.0 / nl, n.1 / nl);
        let travel = (-v1.0, -v1.1);
        let rot_pos = (-n.1, n.0);
        let increasing = rot_pos.0 * travel.0 + rot_pos.1 * travel.1 > 0.0;

        // The central angle of a corner arc is PI - theta, always in (0, PI).
        let a1 = (t1.1 - centre.1).atan2(t1.0 - centre.0);
        let sweep = PI - theta;
        let delta = if increasing { sweep } else { -sweep };
        self.ellipse(centre.0, centre.1, r, r, 0.0, a1, a1 + delta, !increasing);
    }

    /// Convert to a tiny-skia path (no transform applied).
    pub fn to_skia(&self) -> Option<Path> {
        let mut b = PathBuilder::new();
        for s in &self.segs {
            match *s {
                PathSeg::MoveTo(x, y) => b.move_to(x as f32, y as f32),
                PathSeg::LineTo(x, y) => b.line_to(x as f32, y as f32),
                PathSeg::QuadTo(a, b_, x, y) => b.quad_to(a as f32, b_ as f32, x as f32, y as f32),
                PathSeg::CubicTo(a, b_, c, d, x, y) => {
                    b.cubic_to(a as f32, b_ as f32, c as f32, d as f32, x as f32, y as f32)
                }
                PathSeg::Close => b.close(),
            }
        }
        b.finish()
    }

    /// Flatten to line segments (used by hit testing). Subpaths are kept
    /// separate so a point never tests against an edge that spans two
    /// subpaths.
    pub fn flatten(&self) -> Vec<Vec<(f64, f64)>> {
        let mut out: Vec<Vec<(f64, f64)>> = Vec::new();
        let mut cur = (0.0, 0.0);
        let mut sub_start = (0.0, 0.0);
        for s in &self.segs {
            match *s {
                PathSeg::MoveTo(x, y) => {
                    out.push(vec![(x, y)]);
                    cur = (x, y);
                    sub_start = (x, y);
                }
                PathSeg::LineTo(x, y) => {
                    if let Some(sp) = out.last_mut() {
                        sp.push((x, y));
                    }
                    cur = (x, y);
                }
                PathSeg::QuadTo(cx, cy, x, y) => {
                    if let Some(sp) = out.last_mut() {
                        flatten_quad(cur, (cx, cy), (x, y), sp);
                    }
                    cur = (x, y);
                }
                PathSeg::CubicTo(c1x, c1y, c2x, c2y, x, y) => {
                    if let Some(sp) = out.last_mut() {
                        flatten_cubic(cur, (c1x, c1y), (c2x, c2y), (x, y), sp);
                    }
                    cur = (x, y);
                }
                PathSeg::Close => {
                    if let Some(sp) = out.last_mut() {
                        if sp.len() > 1 {
                            sp.push(sub_start);
                        }
                    }
                    cur = sub_start;
                }
            }
        }
        out
    }

    /// Point-in-path test using the given fill rule.
    pub fn contains(&self, x: f64, y: f64, rule: FillRule) -> bool {
        let subs = self.flatten();
        if subs.is_empty() {
            return false;
        }
        let mut winding: i32 = 0;
        let mut crossings: u32 = 0;
        for sp in &subs {
            if sp.len() < 2 {
                continue;
            }
            for pair in sp.windows(2) {
                let (x0, y0) = pair[0];
                let (x1, y1) = pair[1];
                if y0 == y1 {
                    continue;
                }
                // Does the edge straddle the horizontal ray at y going +x?
                if (y0 > y) != (y1 > y) {
                    let t = (y - y0) / (y1 - y0);
                    let xc = x0 + t * (x1 - x0);
                    if xc > x {
                        crossings += 1;
                        // Winding sign: +1 if the edge goes downward (+y).
                        winding += if y1 > y0 { 1 } else { -1 };
                    }
                }
            }
        }
        match rule {
            FillRule::Winding => winding != 0,
            FillRule::EvenOdd => crossings % 2 == 1,
        }
    }
}

const PI: f64 = std::f64::consts::PI;
const TAU: f64 = std::f64::consts::TAU;

/// Point on an ellipse at `angle` (canvas convention: y down, angles
/// clockwise on screen).
pub fn ellipse_point(cx: f64, cy: f64, rx: f64, ry: f64, rotation: f64, angle: f64) -> (f64, f64) {
    let (s, c) = rotation.sin_cos();
    let (sa, ca) = angle.sin_cos();
    let x = rx * ca;
    let y = ry * sa;
    (cx + x * c - y * s, cy + x * s + y * c)
}

/// Cubic Bézier approximation of an elliptical arc from `a0` to `a1`
/// (|a1 - a0| <= PI/2). Returns (start, c1, c2, end).
#[allow(clippy::type_complexity)]
pub fn ellipse_cubic(
    cx: f64,
    cy: f64,
    rx: f64,
    ry: f64,
    rotation: f64,
    a0: f64,
    a1: f64,
) -> ((f64, f64), (f64, f64), (f64, f64), (f64, f64)) {
    let p0 = ellipse_point(cx, cy, rx, ry, rotation, a0);
    let p3 = ellipse_point(cx, cy, rx, ry, rotation, a1);
    let d = (4.0 / 3.0) * ((a1 - a0) / 4.0).tan();
    let (s0, c0) = a0.sin_cos();
    let (s1, c1) = a1.sin_cos();
    // Tangent directions (in the un-rotated ellipse frame).
    let t0 = (-rx * s0, ry * c0);
    let t1 = (-rx * s1, ry * c1);
    let (sr, cr) = rotation.sin_cos();
    let rot = |p: (f64, f64)| (p.0 * cr - p.1 * sr, p.0 * sr + p.1 * cr);
    let t0 = rot(t0);
    let t1 = rot(t1);
    let c1 = (p0.0 + d * t0.0, p0.1 + d * t0.1);
    let c2 = (p3.0 - d * t1.0, p3.1 - d * t1.1);
    (p0, c1, c2, p3)
}

fn flatten_quad(p0: (f64, f64), c: (f64, f64), p1: (f64, f64), out: &mut Vec<(f64, f64)>) {
    let steps = 16;
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let mt = 1.0 - t;
        let x = mt * mt * p0.0 + 2.0 * mt * t * c.0 + t * t * p1.0;
        let y = mt * mt * p0.1 + 2.0 * mt * t * c.1 + t * t * p1.1;
        out.push((x, y));
    }
}

fn flatten_cubic(
    p0: (f64, f64),
    c1: (f64, f64),
    c2: (f64, f64),
    p1: (f64, f64),
    out: &mut Vec<(f64, f64)>,
) {
    let steps = 24;
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let mt = 1.0 - t;
        let a = mt * mt * mt;
        let b = 3.0 * mt * mt * t;
        let c = 3.0 * mt * t * t;
        let d = t * t * t;
        out.push((
            a * p0.0 + b * c1.0 + c * c2.0 + d * p1.0,
            a * p0.1 + b * c1.1 + c * c2.1 + d * p1.1,
        ));
    }
}

/// Parse a Canvas fill-rule string.
pub fn parse_fill_rule(s: &str) -> FillRule {
    if s.eq_ignore_ascii_case("evenodd") {
        FillRule::EvenOdd
    } else {
        FillRule::Winding
    }
}

/// `Point` helper for callers building tiny-skia geometry.
pub fn pt(x: f64, y: f64) -> Point {
    Point::from_xy(x as f32, y as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_to_on_empty_path_seeds_subpath() {
        let mut p = CanvasPath::new();
        p.line_to(10.0, 20.0);
        assert_eq!(p.segs(), &[PathSeg::MoveTo(10.0, 20.0)]);
        p.line_to(30.0, 40.0);
        assert_eq!(p.segs()[1], PathSeg::LineTo(30.0, 40.0));
    }

    #[test]
    fn close_path_starts_fresh_subpath() {
        let mut p = CanvasPath::new();
        p.move_to(0.0, 0.0);
        p.line_to(10.0, 0.0);
        p.close();
        assert!(!p.open);
        p.line_to(20.0, 20.0);
        // The line after closePath must NOT connect from (0,0).
        assert_eq!(p.segs()[3], PathSeg::MoveTo(20.0, 20.0));
    }

    #[test]
    fn rect_is_closed_then_fresh() {
        let mut p = CanvasPath::new();
        p.rect(1.0, 2.0, 3.0, 4.0);
        assert_eq!(
            p.segs(),
            &[
                PathSeg::MoveTo(1.0, 2.0),
                PathSeg::LineTo(4.0, 2.0),
                PathSeg::LineTo(4.0, 6.0),
                PathSeg::LineTo(1.0, 6.0),
                PathSeg::Close,
            ]
        );
        assert!(!p.open);
    }

    #[test]
    fn quad_seeds_from_control_point() {
        let mut p = CanvasPath::new();
        p.quad_to(5.0, 6.0, 50.0, 60.0);
        assert_eq!(p.segs()[0], PathSeg::MoveTo(5.0, 6.0));
        assert_eq!(p.segs()[1], PathSeg::QuadTo(5.0, 6.0, 50.0, 60.0));
    }

    #[test]
    fn arc_connects_from_current_point() {
        let mut p = CanvasPath::new();
        p.move_to(0.0, 0.0);
        p.ellipse(50.0, 50.0, 10.0, 10.0, 0.0, 0.0, PI, false);
        assert_eq!(p.segs()[1], PathSeg::LineTo(60.0, 50.0));
        // Ends at the antipode.
        assert_eq!(p.current_point(), (40.0, 50.0));
    }

    #[test]
    fn arc_to_rounded_corner() {
        let mut p = CanvasPath::new();
        p.move_to(0.0, 0.0);
        p.arc_to(100.0, 0.0, 100.0, 100.0, 20.0);
        // Tangent point on the incoming line is (80, 0).
        let segs = p.segs();
        assert_eq!(segs[1], PathSeg::LineTo(80.0, 0.0));
        // The arc ends on the outgoing line at (100, 20).
        assert_eq!(p.current_point(), (100.0, 20.0));
    }

    #[test]
    fn arc_to_degenerate_is_a_line() {
        let mut p = CanvasPath::new();
        p.move_to(0.0, 0.0);
        p.arc_to(100.0, 0.0, 100.0, 0.0, 20.0); // x1 == x2
        assert_eq!(p.segs()[1], PathSeg::LineTo(100.0, 0.0));
    }

    #[test]
    fn contains_triangle() {
        let mut p = CanvasPath::new();
        p.move_to(0.0, 0.0);
        p.line_to(10.0, 0.0);
        p.line_to(0.0, 10.0);
        p.close();
        assert!(p.contains(1.0, 1.0, FillRule::Winding));
        assert!(p.contains(1.0, 1.0, FillRule::EvenOdd));
        assert!(!p.contains(9.0, 9.0, FillRule::Winding));
        assert!(!p.contains(-1.0, 1.0, FillRule::Winding));
    }

    #[test]
    fn contains_evenodd_hole() {
        let mut p = CanvasPath::new();
        p.rect(0.0, 0.0, 20.0, 20.0);
        p.move_to(5.0, 5.0);
        p.line_to(15.0, 5.0);
        p.line_to(15.0, 15.0);
        p.line_to(5.0, 15.0);
        p.close();
        assert!(
            p.contains(10.0, 10.0, FillRule::Winding),
            "winding fills the hole"
        );
        assert!(
            !p.contains(10.0, 10.0, FillRule::EvenOdd),
            "evenodd leaves the hole"
        );
        assert!(p.contains(2.0, 2.0, FillRule::EvenOdd));
    }

    #[test]
    fn to_skia_roundtrip() {
        let mut p = CanvasPath::new();
        p.move_to(0.0, 0.0);
        p.line_to(10.0, 0.0);
        p.line_to(10.0, 10.0);
        p.close();
        let sk = p.to_skia().expect("path");
        assert_eq!(sk.len(), 4);
    }
}
